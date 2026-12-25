use crate::logging::{self, Event, Reason};
use crate::models::{
    is_valid_champion_icon_url, Account, FlexRank, Freshness, RankFetchError, RankInfo,
    RankProvenance, RankedStats, RecentGame, TftRank,
};
use html_escape::decode_html_entities;
use regex::Regex;
use scraper::{Html, Selector};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

mod games;
mod renewal;
use games::GamesState;
use renewal::{freshness, now_ms, ProfileUpdate, RenewalError, RenewalState, MAX_AGE};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RefreshMode {
    #[default]
    Manual,
    Auto,
    /// Bypass our age threshold, but always respect OP.GG's renewableAt/429.
    Force,
}

/// Provider abstraction used by the manager and by deterministic tests.
pub trait RankProvider: Send + Sync {
    fn fetch_rank(&self, account: &Account) -> RankInfo;
    fn fetch_rank_with_mode(&self, account: &Account, _mode: RefreshMode) -> RankInfo {
        self.fetch_rank(account)
    }
}

#[derive(Clone)]
pub struct RankFetcher {
    client: reqwest::blocking::Client,
    renewal: Arc<RenewalState>,
    games: Arc<GamesState>,
    /// Set when the app is shutting down: no new renewal starts, and one
    /// already running stops waiting, so the exit is not held up by it.
    shutdown: Arc<AtomicBool>,
}

impl Default for RankFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl RankFetcher {
    pub fn new() -> Self {
        Self::with_shutdown(Arc::default())
    }

    /// A fetcher that stops renewing profiles once `shutdown` is set.
    pub fn with_shutdown(shutdown: Arc<AtomicBool>) -> Self {
        let client = reqwest::blocking::Client::builder()
            .user_agent(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                 (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36",
            )
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_else(|error| {
                logging::record(Event::RankClientFailed, Reason::from_request(&error));
                reqwest::blocking::Client::new()
            });
        Self {
            client,
            renewal: Arc::default(),
            games: Arc::default(),
            shutdown,
        }
    }

    fn stopping(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    pub fn fetch_rank(&self, account: &Account) -> RankInfo {
        self.fetch_rank_with_mode(account, RefreshMode::Manual)
    }

    pub fn fetch_rank_with_mode(&self, account: &Account, mode: RefreshMode) -> RankInfo {
        if account.name.trim().is_empty() {
            return RankInfo::unranked();
        }
        let url = self.build_opgg_url(&account.region, &account.name);
        let tft_url = self.build_opgg_tft_url(&account.region, &account.name);
        let mut info = self.fetch_profiles(&url, &tft_url, &account.region, mode);
        // If a network request failed, provenance still describes the retained data.
        for (next, previous) in [
            (&mut info.provenance, &account.rank_provenance),
            (&mut info.flex_provenance, &account.flex_provenance),
            (&mut info.tft_provenance, &account.tft_provenance),
        ] {
            if let (Some(next), Some(previous)) = (next.as_mut(), previous) {
                if next.fetched_at.is_none() {
                    next.fetched_at = previous.fetched_at;
                    next.source_updated_at = previous.source_updated_at;
                    next.freshness = Freshness::Stale;
                    next.fresh_until = None;
                }
            }
        }
        info
    }

    fn fetch_profiles(
        &self,
        lol_url: &str,
        tft_url: &str,
        region: &str,
        mode: RefreshMode,
    ) -> RankInfo {
        let mut rank = self.fetch_rank_from_url(lol_url, region, mode);
        match self.fetch_tft_from_url(tft_url) {
            Ok(tft) => {
                rank.tft = Some(tft);
                rank.riot_id_not_found = Some(false);
                rank.tft_provenance = Some(RankProvenance {
                    source: "OP.GG".into(),
                    fetched_at: Some(now_ms()),
                    ..Default::default()
                });
            }
            Err(reason) => {
                rank.tft_provenance = Some(failed_provenance(reason));
                if rank.riot_id_not_found == Some(true) && reason != Reason::HttpNotFound {
                    rank.riot_id_not_found = None;
                }
            }
        }
        rank
    }

    fn fetch_tft_from_url(&self, url: &str) -> Result<TftRank, Reason> {
        self.fetch_page(url)
            .and_then(|body| {
                let decoded_payload = decode_html_entities(&body).replace("\\\"", "\"");
                if !decoded_payload.contains("profile_icons/profileIcon") {
                    return Err(Reason::ProfileMissing);
                }
                self.parse_tft_profile(&decoded_payload)
            })
            .inspect_err(|reason| logging::record(Event::TftFetchFailed, *reason))
    }

    /// Parse the ranked TFT block of an OP.GG TFT profile payload.
    ///
    /// The page embeds the current set as the first `"entry":{...}` object and
    /// every earlier set as `{"setName":"TFTSetN","entry":{...}}`, newest first.
    pub fn parse_tft_from_opgg(&self, decoded_payload: &str) -> TftRank {
        self.parse_tft_profile(decoded_payload)
            .unwrap_or_else(|_| TftRank::error())
    }

    fn parse_tft_profile(&self, decoded_payload: &str) -> Result<TftRank, Reason> {
        static ENTRY: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r#""entry"\s*:\s*"#).expect("valid TFT entry regex"));
        static SET_NAME: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#""setName"\s*:\s*"([^"]+)"\s*,\s*$"#).expect("valid TFT set regex")
        });
        let mut current: Option<serde_json::Value> = None;
        let mut current_set = None;
        let mut last_set: Option<serde_json::Value> = None;
        let mut malformed = false;
        let mut saw_entry = false;
        for found in ENTRY.find_iter(decoded_payload) {
            saw_entry = true;
            let Some(Ok(value)) =
                serde_json::Deserializer::from_str(&decoded_payload[found.end()..])
                    .into_iter::<serde_json::Value>()
                    .next()
            else {
                malformed = true;
                continue;
            };
            if value.is_null() {
                continue;
            }
            if !value.is_object() {
                malformed = true;
                continue;
            }
            let mut prefix_start = found.start().saturating_sub(80);
            while !decoded_payload.is_char_boundary(prefix_start) {
                prefix_start += 1;
            }
            let prefix = decoded_payload
                .get(prefix_start..found.start())
                .unwrap_or_default();
            match SET_NAME.captures(prefix) {
                None if current.is_none() => current = Some(value),
                Some(captures) if current.is_some() => {
                    let name = captures.get(1).map(|m| m.as_str().to_owned());
                    if current_set.is_none() {
                        current_set = current
                            .as_ref()
                            .and_then(|entry| entry["RANKED_TFT"]["tftSetCoreName"].as_str())
                            .map(str::to_owned);
                    }
                    // Skip the current set if it is repeated in the history list.
                    if name.is_some() && name == current_set {
                        continue;
                    }
                    last_set = Some(value);
                    break;
                }
                _ => {}
            }
        }

        // No entry (or `"entry":null`) is a player without ranked TFT history:
        // Unranked. A truncated entry, or a page that has no entry token at
        // all, cannot prove that and must not be reported as Unranked.
        if current.is_none() && (malformed || !saw_entry) {
            return Err(Reason::ProfileMissing);
        }
        let mut rank = TftRank::default();
        if let Some(ranked) = current
            .as_ref()
            .and_then(|entry| entry.get("RANKED_TFT"))
            .filter(|ranked| !ranked.is_null())
        {
            let Some(tier) = ranked["tier"].as_str() else {
                // An entry we cannot map to a standing is a parsing mismatch,
                // not an unranked player.
                return Err(Reason::ProfileMissing);
            };
            let lp = ranked["leaguePoints"]
                .as_i64()
                .map(|lp| lp.to_string())
                .unwrap_or_default();
            let (tier, division, lp) =
                self.normalize_rank(tier, ranked["rank"].as_str().unwrap_or_default(), &lp);
            rank.tier = tier;
            rank.division = division;
            rank.lp = lp;
        }
        rank.last_set = last_set
            .as_ref()
            .map(|entry| &entry["RANKED_TFT"])
            .and_then(|ranked| {
                let tier = ranked["tier"].as_str()?;
                let (tier, division, _) =
                    self.normalize_rank(tier, ranked["rank"].as_str().unwrap_or_default(), "");
                Some(if division.is_empty() {
                    tier
                } else {
                    format!("{tier} {division}")
                })
            })
            .unwrap_or_else(|| "Unranked".to_owned());
        Ok(rank)
    }

    pub fn build_opgg_tft_url(&self, region: &str, summoner_name: &str) -> String {
        self.build_opgg_url(region, summoner_name)
            .replacen("/lol/summoners/", "/tft/summoners/", 1)
    }

    fn fetch_rank_from_url(&self, url: &str, region: &str, mode: RefreshMode) -> RankInfo {
        self.fetch_from_opgg(url, region, mode)
            .map(|info| self.with_defaults(info))
            .unwrap_or_else(|reason| {
                logging::record(Event::RankFetchFailed, reason);
                let provenance = failed_provenance(reason);
                RankInfo {
                    riot_id_not_found: (reason == Reason::HttpNotFound).then_some(true),
                    provenance: Some(provenance.clone()),
                    flex_provenance: Some(provenance),
                    ..RankInfo::error()
                }
            })
    }

    pub fn build_opgg_url(&self, region: &str, summoner_name: &str) -> String {
        let (game_name, tagline) = Self::split_riot_id(summoner_name);
        let mut formatted_name = urlencoding::encode(&game_name).into_owned();
        if !tagline.is_empty() {
            formatted_name.push('-');
            formatted_name.push_str(&urlencoding::encode(&tagline));
        }
        format!("https://op.gg/lol/summoners/{region}/{formatted_name}")
    }

    pub fn split_riot_id(summoner_name: &str) -> (String, String) {
        match summoner_name.rsplit_once('#') {
            Some((game_name, tagline)) => (game_name.trim().to_owned(), tagline.trim().to_owned()),
            None => (summoner_name.trim().to_owned(), String::new()),
        }
    }

    fn fetch_page(&self, url: &str) -> Result<String, Reason> {
        self.request_text(self.client.get(url))
    }

    /// Any 429 starts the renewal cooldown; it never blocks plain profile reads.
    fn request_text(&self, request: reqwest::blocking::RequestBuilder) -> Result<String, Reason> {
        let response = request
            .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
            .send()
            .map_err(|error| Reason::from_request(&error))?;
        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            self.renewal.set_cooldown(
                response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(renewal::retry_after),
            );
        }
        let response = response
            .error_for_status()
            .map_err(|error| Reason::from_request(&error))?;
        response.text().map_err(|error| {
            if error.is_timeout() {
                Reason::Timeout
            } else {
                Reason::ResponseBody
            }
        })
    }

    fn fetch_from_opgg(
        &self,
        url: &str,
        region: &str,
        mode: RefreshMode,
    ) -> Result<RankInfo, Reason> {
        let mut body = self.fetch_page(url)?;
        let (mut rank, profile, mut puuid) = self.parse_document(&body)?;
        let mut provenance = sourced_provenance(profile.as_ref().and_then(|p| p.updated_at));
        // A renewal takes several requests and waits: never start one during shutdown.
        if let Some(profile) = profile.filter(|p| !self.stopping() && p.should_renew(mode, now_ms())) {
            match self.renew_profile(url, region, &body, &profile) {
                // Shutting down: keep the profile as read rather than re-fetch it.
                Ok(_) if self.stopping() => provenance.renewal_attempted = true,
                Ok(finished_at) => {
                    provenance.renewal_attempted = true;
                    match self.fetch_page(url).and_then(|next| {
                        let parsed = self.parse_document(&next)?;
                        body = next;
                        Ok(parsed)
                    }) {
                        Ok((next, profile, next_puuid)) => {
                            rank = next;
                            puuid = next_puuid;
                            provenance = sourced_provenance(profile.and_then(|p| p.updated_at));
                            provenance.renewal_attempted = true;
                            provenance.renewal_succeeded = provenance.freshness == Freshness::Fresh
                                && provenance
                                    .source_updated_at
                                    .is_some_and(|at| at >= finished_at);
                            if !provenance.renewal_succeeded {
                                provenance.freshness = Freshness::Stale;
                                provenance.fresh_until = None;
                                provenance.error = Some(RankFetchError::RenewalFailed);
                            }
                        }
                        Err(reason) => {
                            provenance.error = Some(fetch_error(reason));
                            provenance.freshness = Freshness::Stale;
                            provenance.fresh_until = None;
                        }
                    }
                }
                // Stopped for shutdown before anything was sent: not a failure.
                Err(RenewalError::NotSent(_)) if self.stopping() => {}
                Err(RenewalError::NotSent(error)) => provenance.error = Some(error),
                Err(RenewalError::Failed(error)) => {
                    provenance.renewal_attempted = true;
                    provenance.error = Some(error);
                }
            }
        }
        if !self.stopping() && !self.renewal.rate_limited() {
            if let Some(puuid) = puuid.as_deref() {
                let (solo_games, flex_games) =
                    self.fetch_recent_game_queues_from_opgg(&body, url, region, puuid);
                if let Ok(games) = solo_games {
                    rank.recent_games = Some(games);
                }
                if let Ok(games) = flex_games {
                    rank.flex_recent_games = Some(games);
                }
            }
        }
        rank.flex_provenance = Some(flex_provenance(provenance.clone(), rank.flex.is_some()));
        if rank.tier == "Error" {
            // A readable Flex section is still useful if Solo parsing failed.
            // Keep the Solo result stale while retaining Flex's own provenance.
            provenance.error = Some(RankFetchError::ParsingFailed);
            provenance.freshness = Freshness::Stale;
            provenance.fresh_until = None;
        }
        rank.provenance = Some(provenance);
        Ok(rank)
    }

    /// Parse a fetched document independently of the network and renewal protocol.
    pub fn parse_profile(&self, body: &str) -> Result<RankInfo, Reason> {
        self.parse_document(body).map(|(rank, _, _)| rank)
    }

    /// Decode once, then read standing, OP.GG's update metadata, and PUUID.
    fn parse_document(
        &self,
        body: &str,
    ) -> Result<(RankInfo, Option<ProfileUpdate>, Option<String>), Reason> {
        let decoded_payload = decode_html_entities(&body).replace("\\\"", "\"");
        if !decoded_payload.contains("profile_icons/profileIcon") {
            return Err(Reason::ProfileMissing);
        }

        let soup = Html::parse_document(body);
        let flex = self.parse_flex_rank(&soup);
        let mut rank = match self.parse_current_rank_from_opgg(&soup, &decoded_payload) {
            Ok(rank) => rank,
            Err(_) if flex.is_some() => RankInfo::error(),
            Err(reason) => return Err(reason),
        };
        rank.level = self.parse_level_from_opgg(&soup, &decoded_payload);
        rank.ranked_stats = meta_description(&soup).and_then(|text| parse_ranked_stats(&text));
        rank.flex = flex;
        rank.recent_games = parse_recent_games(&soup, body, games::SOLO_QUEUE);
        rank.flex_recent_games = parse_recent_games(&soup, body, games::FLEX_QUEUE);
        let (reached, finished) = self.parse_last_season_from_opgg(&decoded_payload);
        rank.reached_last_season = reached;
        rank.finished_last_season = finished;
        rank.riot_id_not_found = Some(false);
        let puuid = opgg_puuid(&soup);
        Ok((rank, ProfileUpdate::parse(&decoded_payload), puuid))
    }

    /// Read only the profile's Flex section, excluding the top tier and history.
    /// Missing/unrecognized markup is unknown, never an invented Unranked rank.
    fn parse_flex_rank(&self, soup: &Html) -> Option<FlexRank> {
        let sections = Selector::parse("aside > section").ok()?;
        let heading = Selector::parse(":scope > div:first-child span").ok()?;
        let body_selector = Selector::parse(":scope > div:nth-child(2) > div:first-child").ok()?;
        let strong = Selector::parse("strong").ok()?;
        let section = soup.select(&sections).find(|section| {
            section.select(&heading).any(|span| span.text().collect::<String>().trim() == "Ranked Flex")
        })?;
        let mut rank = FlexRank {
            tier: "Unranked".into(), division: String::new(), lp: String::new(),
            last_season: "N/A".into(), ranked_stats: None,
        };
        let unranked = Selector::parse(":scope > div:first-child > strong").ok()?;
        if section.select(&unranked).any(|node| node.text().collect::<String>().trim() == "Unranked") {
            return Some(rank);
        }
        let body = section.select(&body_selector).next()?;
        let text = body.text().collect::<Vec<_>>().join(" ");
        let current = body.select(&strong).next()?;
        let current_block = scraper::ElementRef::wrap(current.parent()?)?;
        let current_text = current_block.text().collect::<Vec<_>>().join(" ");
        let (tier, division, lp) = self.parse_rank_text(&current_text)?;
        rank.tier = tier;
        rank.division = division;
        rank.lp = lp;
        // The first stats row belongs to the current rank, before Top tier.
        static RECORD: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"([\d,]+)\s*W\s*([\d,]+)\s*L\s*Win rate\s*(\d{1,3})\s*%")
                .expect("valid Flex record regex")
        });
        if let Some(captures) = RECORD.captures(&text) {
            let wins = captures[1].replace(',', "").parse::<u32>();
            let losses = captures[2].replace(',', "").parse::<u32>();
            let win_rate = captures[3].parse::<u8>();
            if let (Ok(wins), Ok(losses), Ok(win_rate)) = (wins, losses, win_rate) {
                if win_rate <= 100 {
                    rank.ranked_stats = Some(RankedStats {
                        wins,
                        losses,
                        win_rate,
                    });
                }
            }
        }
        let cells = Selector::parse("table tbody tr:first-child td").ok()?;
        let history: Vec<_> = section.select(&cells).map(|cell| cell.text().collect::<String>()).collect();
        if history.len() >= 3 {
            rank.last_season = self.format_history_rank(&history[1], &self.clean_lp_value(&history[2]));
        }
        Some(rank)
    }

    /// Read the current standing from the profile's own summary or `tier_info`.
    ///
    /// Three outcomes, deliberately kept apart: a ranked tier, an explicitly
    /// unranked profile, and a payload we cannot read. The profile icon alone
    /// only proves that the profile exists, so an unreadable payload is an
    /// error that makes the caller keep the last known standing instead of
    /// reporting an invented `Unranked`.
    pub fn parse_current_rank_from_opgg(
        &self,
        soup: &Html,
        decoded_payload: &str,
    ) -> Result<RankInfo, Reason> {
        let description = meta_description(soup);
        let mut tier = None;
        let mut division = String::new();
        let mut lp = String::new();

        if let Some((parsed_tier, parsed_division, parsed_lp)) = description
            .as_deref()
            .and_then(|text| self.parse_rank_text(text))
        {
            tier = Some(parsed_tier);
            division = parsed_division;
            lp = parsed_lp;
        } else if is_explicitly_unranked(description.as_deref()) {
            // OP.GG prints the level instead of a tier for unranked profiles.
            // Never use another player's or a historical tier_info for them.
            tier = Some("Unranked".to_owned());
        } else {
            static TIER_INFO: LazyLock<Regex> = LazyLock::new(|| {
                let pattern = r#""tier_info":\{"lp":(?P<lp>\d+),"tier":"(?P<tier>[A-Z_]+)","label":"(?P<label>[^"]+)"\}"#;
                Regex::new(pattern).expect("valid OP.GG tier regex")
            });
            if let Some(captures) = TIER_INFO.captures_iter(decoded_payload).last() {
                let label = captures
                    .name("label")
                    .map(|value| value.as_str())
                    .unwrap_or_default();
                let (normalized_tier, normalized_division, normalized_lp) = self.normalize_rank(
                    captures
                        .name("tier")
                        .map(|value| value.as_str())
                        .unwrap_or_default(),
                    &self.division_from_label(label),
                    captures
                        .name("lp")
                        .map(|value| value.as_str())
                        .unwrap_or_default(),
                );
                tier = Some(normalized_tier);
                division = normalized_division;
                lp = normalized_lp;
            }
        }

        let Some(tier) = tier else {
            return Err(Reason::ProfileMissing);
        };
        Ok(RankInfo {
            tier,
            division,
            lp,
            ..RankInfo::default()
        })
    }

    pub fn parse_level_from_opgg(&self, soup: &Html, decoded_payload: &str) -> String {
        if let Some(description) = meta_description(soup) {
            static LEVEL: LazyLock<Regex> =
                LazyLock::new(|| Regex::new(r"\bLv\.\s*(\d+)\b").expect("valid level regex"));
            if let Some(captures) = LEVEL.captures(&description) {
                return captures
                    .get(1)
                    .map(|value| value.as_str().to_owned())
                    .unwrap_or_default();
            }
        }

        static PROFILE_LEVEL: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?s)profile_icons/profileIcon\d+\.jpg.{0,1200}?<span[^>]*>(\d+)</span>")
                .expect("valid profile level regex")
        });
        if let Some(captures) = PROFILE_LEVEL.captures(decoded_payload) {
            return captures
                .get(1)
                .map(|value| value.as_str().to_owned())
                .unwrap_or_default();
        }

        static REACT_LEVEL: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"(?s)profile_icons/profileIcon\d+\.jpg.{0,1600}?"children":(\d+)"#)
                .expect("valid react level regex")
        });
        REACT_LEVEL
            .captures(decoded_payload)
            .and_then(|captures| captures.get(1))
            .map(|value| value.as_str().to_owned())
            .unwrap_or_default()
    }

    pub fn parse_last_season_from_opgg(&self, decoded_payload: &str) -> (String, String) {
        static HISTORY: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r#""rank_entries"\s*:\s*"#).expect("valid history regex"));

        for entry in HISTORY.find_iter(decoded_payload) {
            // Parse one complete season object from the surrounding React payload.
            // Field order and additional rank metadata must not affect extraction.
            let Some(Ok(entries)) =
                serde_json::Deserializer::from_str(&decoded_payload[entry.end()..])
                    .into_iter::<serde_json::Value>()
                    .next()
            else {
                continue;
            };
            let format_rank = |key: &str| {
                let tier = entries[key]["tier"].as_str().unwrap_or_default();
                let lp = match &entries[key]["lp"] {
                    serde_json::Value::String(value) => value.clone(),
                    serde_json::Value::Number(value) => value.to_string(),
                    _ => String::new(),
                };
                self.format_history_rank(tier, &self.clean_lp_value(&lp))
            };
            let high_rank = format_rank("high_rank_info");
            let finished_rank = format_rank("rank_info");
            if !high_rank.is_empty() || !finished_rank.is_empty() {
                return (
                    if high_rank.is_empty() {
                        finished_rank.clone()
                    } else {
                        high_rank.clone()
                    },
                    if finished_rank.is_empty() {
                        high_rank
                    } else {
                        finished_rank
                    },
                );
            }
        }
        ("Unranked".to_owned(), "Unranked".to_owned())
    }

    pub fn parse_rank_text(&self, text: &str) -> Option<(String, String, String)> {
        static RANK: LazyLock<Regex> = LazyLock::new(|| {
            let pattern = r"(?i)\b(?P<tier>Challenger|Grandmaster|Master|Diamond|Emerald|Platinum|Gold|Silver|Bronze|Iron)\s*(?P<division>IV|III|II|I|[1-4])?\s+(?P<lp>[\d,]+)\s*LP\b";
            Regex::new(pattern).expect("valid rank regex")
        });
        let captures = RANK.captures(text)?;
        Some(
            self.normalize_rank(
                captures.name("tier")?.as_str(),
                captures
                    .name("division")
                    .map(|value| value.as_str())
                    .unwrap_or_default(),
                captures.name("lp")?.as_str(),
            ),
        )
    }

    pub fn normalize_rank(&self, tier: &str, division: &str, lp: &str) -> (String, String, String) {
        let normalized_tier = tier
            .replace('_', " ")
            .split_whitespace()
            .map(|part| {
                let mut chars = part.chars();
                match chars.next() {
                    Some(first) => {
                        first.to_uppercase().collect::<String>()
                            + &chars.as_str().to_ascii_lowercase()
                    }
                    None => String::new(),
                }
            })
            .collect::<String>();
        let normalized_tier = if normalized_tier.eq_ignore_ascii_case("grandmaster") {
            "Grandmaster".to_owned()
        } else {
            normalized_tier
        };
        let division_upper = division.trim().to_ascii_uppercase();
        let normalized_division = match division_upper.as_str() {
            "1" => "I",
            "2" => "II",
            "3" => "III",
            "4" => "IV",
            other => other,
        };
        let normalized_division = if matches!(
            normalized_tier.as_str(),
            "Challenger" | "Grandmaster" | "Master"
        ) {
            String::new()
        } else {
            normalized_division.to_owned()
        };
        (
            normalized_tier,
            normalized_division,
            lp.replace(',', "").trim().to_owned(),
        )
    }

    pub fn division_from_label(&self, label: &str) -> String {
        static DIVISION: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\b[A-Z]+\s+([1-4])\b").expect("valid division regex"));
        DIVISION
            .captures(label)
            .and_then(|captures| captures.get(1))
            .map(|value| value.as_str().to_owned())
            .unwrap_or_default()
    }

    pub fn format_history_rank(&self, tier_text: &str, lp: &str) -> String {
        let tier_text = tier_text.trim();
        if tier_text.is_empty() {
            return String::new();
        }
        static RANK: LazyLock<Regex> = LazyLock::new(|| {
            let pattern = r"(?i)^(?P<tier>Challenger|Grandmaster|Master|Diamond|Emerald|Platinum|Gold|Silver|Bronze|Iron)\s*(?P<division>IV|III|II|I|[1-4])?";
            Regex::new(pattern).expect("valid history rank regex")
        });
        let Some(captures) = RANK.captures(tier_text) else {
            return title_case(tier_text);
        };
        let (tier, division, _) = self.normalize_rank(
            captures
                .name("tier")
                .map(|value| value.as_str())
                .unwrap_or_default(),
            captures
                .name("division")
                .map(|value| value.as_str())
                .unwrap_or_default(),
            lp,
        );
        let mut parts = vec![tier];
        if !division.is_empty() {
            parts.push(division);
        }
        if !lp.is_empty() {
            parts.push(format!("{lp}LP"));
        }
        parts.join(" ")
    }

    pub fn clean_lp_value(&self, value: &str) -> String {
        let value = value.trim();
        if value == "null" || value.is_empty() {
            String::new()
        } else {
            value.trim_matches('"').replace(',', "")
        }
    }

    /// Fill in the historical-season labels only. The current tier is never
    /// defaulted here: the parser either found a standing or reported an error,
    /// so an empty tier can no longer become an invented `Unranked`.
    fn with_defaults(&self, mut rank: RankInfo) -> RankInfo {
        if rank.reached_last_season.is_empty() {
            rank.reached_last_season = "Unranked".to_owned();
        }
        if rank.finished_last_season.is_empty() {
            rank.finished_last_season = "Unranked".to_owned();
        }
        rank
    }
}

impl RankProvider for RankFetcher {
    fn fetch_rank(&self, account: &Account) -> RankInfo {
        RankFetcher::fetch_rank(self, account)
    }
    fn fetch_rank_with_mode(&self, account: &Account, mode: RefreshMode) -> RankInfo {
        RankFetcher::fetch_rank_with_mode(self, account, mode)
    }
}

fn fetch_error(reason: Reason) -> RankFetchError {
    match reason {
        Reason::HttpNotFound => RankFetchError::ProfileNotFound,
        Reason::HttpRateLimited => RankFetchError::RateLimited,
        Reason::HttpForbidden | Reason::HttpUnauthorized => RankFetchError::Forbidden,
        Reason::Timeout => RankFetchError::Timeout,
        Reason::ProfileMissing | Reason::ResponseBody => RankFetchError::ParsingFailed,
        _ => RankFetchError::ProviderUnavailable,
    }
}

fn sourced_provenance(source_updated_at: Option<u64>) -> RankProvenance {
    let now = now_ms();
    let freshness = freshness(source_updated_at, now);
    RankProvenance {
        source: "OP.GG".into(),
        fetched_at: Some(now),
        source_updated_at,
        freshness,
        fresh_until: source_updated_at
            .filter(|_| freshness == Freshness::Fresh)
            .map(|at| at + MAX_AGE.as_millis() as u64),
        ..Default::default()
    }
}

fn flex_provenance(mut profile: RankProvenance, verified: bool) -> RankProvenance {
    if !verified {
        // The profile was fetched, but its Flex standing could not be verified.
        // Do not report this request's timestamps as the age of the retained rank.
        profile.fetched_at = None;
        profile.source_updated_at = None;
        profile.fresh_until = None;
        profile.freshness = Freshness::Stale;
        profile.error = Some(RankFetchError::ParsingFailed);
    }
    profile
}

fn failed_provenance(reason: Reason) -> RankProvenance {
    RankProvenance {
        source: "OP.GG".into(),
        error: Some(fetch_error(reason)),
        ..Default::default()
    }
}

fn meta_description(soup: &Html) -> Option<String> {
    let selector = Selector::parse(r#"meta[name="description"]"#).ok()?;
    soup.select(&selector)
        .find_map(|element| element.value().attr("content").map(str::to_owned))
}

fn parse_ranked_stats(description: &str) -> Option<RankedStats> {
    static STATS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?P<wins>[\d,]+)\s*Win\s+(?P<losses>[\d,]+)\s*Lose\s+Win rate\s+(?P<rate>\d{1,3})%$")
            .expect("valid OP.GG ranked stats regex")
    });
    // Champion summaries also contain Win/Lose text, preceded by a name.
    // Only a complete, standalone account-record segment is authoritative.
    let captures = description
        .split('/')
        .find_map(|part| STATS.captures(part.trim()))?;
    let wins = captures
        .name("wins")?
        .as_str()
        .replace(',', "")
        .parse()
        .ok()?;
    let losses = captures
        .name("losses")?
        .as_str()
        .replace(',', "")
        .parse()
        .ok()?;
    let rate: u16 = captures.name("rate")?.as_str().parse().ok()?;
    (rate <= 100).then_some(RankedStats {
        wins,
        losses,
        win_rate: rate as u8,
    })
}

fn parse_recent_games(soup: &Html, body: &str, queue: &str) -> Option<Vec<RecentGame>> {
    static VERSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"meta/images/lol/(?P<version>\d+\.\d+\.\d+)/champion/")
            .expect("valid OP.GG champion asset version regex")
    });
    let version = VERSION
        .captures(body)
        .and_then(|capture| capture.name("version"))
        .map(|capture| capture.as_str())?;
    static JSON_LD: LazyLock<Selector> = LazyLock::new(|| {
        Selector::parse(r#"script[type="application/ld+json"]"#).expect("valid JSON-LD selector")
    });
    let items = soup.select(&JSON_LD).find_map(|script| {
        let source = script.text().collect::<String>();
        let document = serde_json::from_str::<serde_json::Value>(&source).ok()?;
        recent_games_list(&document).map(|items| items.to_vec())
    })?;
    let games: Vec<_> = items.iter().filter_map(|entry| {
        let game = entry.get("item")?;
        let properties = game.get("additionalProperty")?.as_array()?;
        let property = |name: &str| properties.iter()
            .find(|property| property.get("name").and_then(serde_json::Value::as_str) == Some(name))
            .and_then(|property| property.get("value"))
            .and_then(serde_json::Value::as_str);
        if property("queueType")? != queue { return None; }
        let champion = property("champion")?.trim();
        let won = match property("result")?.to_ascii_uppercase().as_str() {
            "WIN" => true,
            "LOSE" => false,
            _ => return None,
        };
        let icon_key = champion_asset_key(champion)?;
        Some(RecentGame {
            champion: champion.to_owned(),
            icon_url: format!("https://opgg-static.akamaized.net/meta/images/lol/{version}/champion/{icon_key}.png?image=c_crop,h_103,w_103,x_9,y_9/q_auto:good,f_webp,w_80,h_80"),
            won,
        })
    }).take(10).collect();
    // Inline JSON-LD is a partial, mixed-queue list: no matching entries do
    // not prove that this queue's history is empty.
    (!games.is_empty()).then_some(games)
}

fn recent_games_list(value: &serde_json::Value) -> Option<&[serde_json::Value]> {
    match value {
        serde_json::Value::Object(object) => {
            let is_recent_games = object
                .get("@id")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|id| id.ends_with("#recent-games"));
            let is_item_list =
                object.get("@type").and_then(serde_json::Value::as_str) == Some("ItemList");
            if is_recent_games && is_item_list {
                return object
                    .get("itemListElement")
                    .and_then(serde_json::Value::as_array)
                    .map(Vec::as_slice);
            }
            object.values().find_map(recent_games_list)
        }
        serde_json::Value::Array(values) => values.iter().find_map(recent_games_list),
        _ => None,
    }
}

fn champion_asset_key(name: &str) -> Option<String> {
    let normalized = name.trim().to_ascii_lowercase();
    let known = match normalized.as_str() {
        "aurelion sol" => Some("AurelionSol"),
        "bel'veth" => Some("Belveth"),
        "cho'gath" => Some("Chogath"),
        "dr. mundo" => Some("DrMundo"),
        "jarvan iv" => Some("JarvanIV"),
        "kai'sa" => Some("Kaisa"),
        "kha'zix" => Some("Khazix"),
        "kog'maw" => Some("KogMaw"),
        "k'sante" => Some("KSante"),
        "leblanc" => Some("Leblanc"),
        "lee sin" => Some("LeeSin"),
        "miss fortune" => Some("MissFortune"),
        "nunu" | "nunu & willump" => Some("Nunu"),
        "renata glasc" => Some("Renata"),
        "rek'sai" => Some("RekSai"),
        "tahm kench" => Some("TahmKench"),
        "twisted fate" => Some("TwistedFate"),
        "vel'koz" => Some("Velkoz"),
        "wukong" | "monkey king" => Some("MonkeyKing"),
        "xin zhao" => Some("XinZhao"),
        _ => None,
    };
    if let Some(key) = known {
        return Some(key.to_owned());
    }
    let key = name
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().collect::<String>() + chars.as_str()
            })
        })
        .collect::<String>();
    (!key.is_empty() && key.len() <= 32).then_some(key)
}

struct OpggGamesPage {
    data: Vec<serde_json::Value>,
    meta: serde_json::Value,
}

fn opgg_puuid(soup: &Html) -> Option<String> {
    static JSON_LD: LazyLock<Selector> = LazyLock::new(|| {
        Selector::parse(r#"script[type="application/ld+json"]"#).expect("valid JSON-LD selector")
    });
    soup.select(&JSON_LD).find_map(|script| {
        let document =
            serde_json::from_str::<serde_json::Value>(&script.text().collect::<String>()).ok()?;
        find_opgg_puuid(&document)
    })
}

fn find_opgg_puuid(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::Object(object) => {
            if let Some(identifiers) = object
                .get("identifier")
                .and_then(serde_json::Value::as_array)
            {
                if let Some(puuid) = identifiers.iter().find_map(|identifier| {
                    (identifier.get("name").and_then(serde_json::Value::as_str) == Some("puuid"))
                        .then(|| identifier.get("value").and_then(serde_json::Value::as_str))
                        .flatten()
                }) {
                    return Some(puuid.to_owned());
                }
            }
            object.values().find_map(find_opgg_puuid)
        }
        serde_json::Value::Array(values) => values.iter().find_map(find_opgg_puuid),
        _ => None,
    }
}

fn parse_opgg_action_page(response: &str) -> Option<OpggGamesPage> {
    response.lines().find_map(|line| {
        let (_, json) = line.split_once(':')?;
        let value = serde_json::from_str::<serde_json::Value>(json).ok()?;
        Some(OpggGamesPage {
            data: value.get("data")?.as_array()?.to_vec(),
            meta: serde_json::Value::Object(value.get("meta")?.as_object()?.clone()),
        })
    })
}

fn parse_opgg_action_games(data: &[serde_json::Value]) -> Vec<RecentGame> {
    data.iter()
        .filter_map(|game| {
            let champion = game.get("champion")?;
            let name = champion.get("name")?.as_str()?.trim();
            let won = match game
                .get("game_result")?
                .as_str()?
                .to_ascii_uppercase()
                .as_str()
            {
                "WIN" | "VICTORY" => true,
                "LOSE" | "DEFEAT" => false,
                _ => return None,
            };
            let icon_url = champion.get("image_url")?.as_str()?;
            if !is_valid_champion_icon_url(icon_url) {
                return None;
            }
            Some(RecentGame {
                champion: name.to_owned(),
                icon_url: icon_url.to_owned(),
                won,
            })
        })
        .take(10)
        .collect()
}

/// Whether OP.GG's summary states that this profile has no current tier.
///
/// Unranked summaries carry either the literal `Unranked` label or the
/// account level where a ranked summary carries the tier (`Name#TAG / Lv. 83`).
/// The level marker is the evidence; a merely unfamiliar summary is not.
fn is_explicitly_unranked(description: Option<&str>) -> bool {
    static UNRANKED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\bUnranked\b|\b(?:lv\.?|level)\s*\d+\b")
            .expect("valid unranked summary regex")
    });
    description.is_some_and(|text| UNRANKED.is_match(text))
}

fn title_case(value: &str) -> String {
    value
        .split_whitespace()
        .map(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .map(|first| {
                    first.to_uppercase().collect::<String>() + &chars.as_str().to_ascii_lowercase()
                })
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_history_keeps_queues_separate_and_ignores_unlabelled_matches() {
        let html = r##"
        <img src="meta/images/lol/16.20.1/champion/Zeri.png">
        <script type="application/ld+json">{"@type":"ItemList","@id":"#recent-games","itemListElement":[
          {"item":{"additionalProperty":[{"name":"queueType","value":"SOLORANKED"},{"name":"champion","value":"Zeri"},{"name":"result","value":"WIN"}]}},
          {"item":{"additionalProperty":[{"name":"queueType","value":"FLEXRANKED"},{"name":"champion","value":"Varus"},{"name":"result","value":"LOSE"}]}},
          {"item":{"additionalProperty":[{"name":"champion","value":"Sona"},{"name":"result","value":"WIN"}]}}
        ]}</script>"##;
        let soup = Html::parse_document(html);
        let solo = parse_recent_games(&soup, html, "SOLORANKED").unwrap();
        let flex = parse_recent_games(&soup, html, "FLEXRANKED").unwrap();
        assert_eq!(solo.len(), 1);
        assert_eq!(solo[0].champion, "Zeri");
        assert_eq!(flex.len(), 1);
        assert_eq!(flex[0].champion, "Varus");
        assert!(parse_recent_games(&soup, html, "ARAM").is_none());
    }

    #[test]
    fn unreadable_flex_does_not_inherit_the_profile_fetch_time() {
        let profile = RankProvenance {
            source: "OP.GG".into(),
            fetched_at: Some(200),
            source_updated_at: Some(100),
            freshness: Freshness::Fresh,
            fresh_until: Some(500),
            ..Default::default()
        };

        let flex = flex_provenance(profile, false);

        assert_eq!(flex.fetched_at, None);
        assert_eq!(flex.source_updated_at, None);
        assert_eq!(flex.fresh_until, None);
        assert_eq!(flex.freshness, Freshness::Stale);
        assert_eq!(flex.error, Some(RankFetchError::ParsingFailed));
    }

    #[test]
    fn ranked_record_does_not_use_a_champions_record() {
        let description = "Player#RU / Lv. 83 / Zeri - 8Win 3Lose Win rate 73%";
        assert_eq!(parse_ranked_stats(description), None);
        assert_eq!(
            parse_ranked_stats("Player#RU / Diamond II 75 LP / 47Win 33Lose Win rate 59% / Zeri - 8Win 3Lose Win rate 73%"),
            Some(RankedStats { wins: 47, losses: 33, win_rate: 59 })
        );
    }

    #[test]
    fn parses_ranked_stats_and_recent_games_from_opgg_json_ld() {
        let html = r##"
          <meta name="description" content="Player#RU / Diamond II 75 LP / 47Win 33Lose Win rate 59%">
          <img src="https://opgg-static.akamaized.net/meta/images/profile_icons/profileIcon6.jpg">
          <img src="https://opgg-static.akamaized.net/meta/images/lol/16.20.1/champion/Zeri.png">
          <script type="application/ld+json">{"@graph":[
            {"@id":"#recent-games","@type":"ItemList","itemListElement":[
              {"item":{"additionalProperty":[{"name":"queueType","value":"SOLORANKED"},{"name":"champion","value":"Zeri"},{"name":"result","value":"WIN"}]}}
            ]},
            {"@type":"Person","identifier":[{"name":"puuid","value":"fixture-puuid"}]}
          ]}</script>
        "##;
        let rank = RankFetcher::new().parse_profile(html).unwrap();
        let soup = Html::parse_document(html);
        assert_eq!(opgg_puuid(&soup).as_deref(), Some("fixture-puuid"));
        assert_eq!(
            rank.ranked_stats,
            Some(RankedStats {
                wins: 47,
                losses: 33,
                win_rate: 59
            })
        );
        assert_eq!(rank.recent_games.unwrap(), vec![RecentGame {
            champion: "Zeri".into(),
            icon_url: "https://opgg-static.akamaized.net/meta/images/lol/16.20.1/champion/Zeri.png?image=c_crop,h_103,w_103,x_9,y_9/q_auto:good,f_webp,w_80,h_80".into(),
            won: true,
        }]);
        assert_eq!(parse_ranked_stats("Player / Diamond II"), None);
        assert_eq!(
            parse_ranked_stats("Player / 1Win 1Lose Win rate 101%"),
            None
        );
    }

    #[test]
    fn parses_flex_stats_with_commas_and_keeps_rank_when_win_rate_is_invalid() {
        let html = r#"<aside><section>
            <div><span>Ranked Flex</span></div>
            <div><div><div><strong>Emerald II</strong><span>45 LP</span></div>1,024W 980L Win rate 51%</div></div>
            <table><tbody><tr><td>S2025</td><td>Platinum I</td><td>80 LP</td></tr></tbody></table>
        </section></aside>"#;
        let flex = RankFetcher::new()
            .parse_flex_rank(&Html::parse_document(html))
            .unwrap();
        assert_eq!(flex.tier, "Emerald");
        assert_eq!(flex.division, "II");
        assert_eq!(flex.lp, "45");
        assert_eq!(
            flex.ranked_stats,
            Some(RankedStats {
                wins: 1024,
                losses: 980,
                win_rate: 51,
            })
        );

        let bad_rate = html.replace("Win rate 51%", "Win rate 999%");
        let flex = RankFetcher::new()
            .parse_flex_rank(&Html::parse_document(&bad_rate))
            .unwrap();
        assert_eq!(flex.tier, "Emerald");
        assert_eq!(flex.ranked_stats, None);
    }

    #[test]
    fn parses_opgg_match_action_rows_without_accepting_unknown_results() {
        let zeri_url = "https://opgg-static.akamaized.net/meta/images/lol/16.20.1/champion/Zeri.png";
        let varus_url = "https://opgg-static.akamaized.net/meta/images/lol/16.20.1/champion/Varus.png";
        let response = format!(
            concat!(
                "0:{{\"a\":\"$@1\",\"f\":\"\",\"b\":\"fixture\"}}\n",
                "1:{{\"data\":[",
                "{{\"game_result\":\"VICTORY\",\"champion\":{{\"name\":\"Zeri\",\"image_url\":\"{}\"}}}},",
                "{{\"game_result\":\"DEFEAT\",\"champion\":{{\"name\":\"Varus\",\"image_url\":\"{}\"}}}},",
                "{{\"game_result\":\"UNKNOWN\",\"champion\":{{\"name\":\"Sona\",\"image_url\":\"{}\"}}}},",
                "{{\"game_result\":\"VICTORY\",\"champion\":{{\"name\":\"BadSvg\",\"image_url\":\"data:image/svg+xml,<svg></svg>\"}}}},",
                "{{\"game_result\":\"VICTORY\",\"champion\":{{\"name\":\"Evil\",\"image_url\":\"https://evil.example/a.png\"}}}}",
                "],\"meta\":{{\"last_game_created_at\":\"2026-09-15T19:45:01+09:00\"}}}}"
            ),
            zeri_url, varus_url, zeri_url
        );
        let page = parse_opgg_action_page(&response).unwrap();
        assert_eq!(
            page.meta["last_game_created_at"].as_str(),
            Some("2026-09-15T19:45:01+09:00")
        );
        assert_eq!(
            parse_opgg_action_games(&page.data),
            vec![
                RecentGame {
                    champion: "Zeri".into(),
                    icon_url: zeri_url.into(),
                    won: true,
                },
                RecentGame {
                    champion: "Varus".into(),
                    icon_url: varus_url.into(),
                    won: false,
                },
            ]
        );
    }

    #[test]
    fn parses_current_rank_and_level() {
        let html_doc = r#"
        <html><head><meta name="description" content="Hide on bush#KR1 / Challenger 1 1952LP / 248Win 186Lose Win rate 57%"/></head>
        <body><img src="https://opgg-static.akamaized.net/meta/images/profile_icons/profileIcon6.jpg"/><div><span>909</span></div></body></html>
        "#;
        let soup = Html::parse_document(html_doc);
        let fetcher = RankFetcher::new();
        assert_eq!(
            fetcher.parse_current_rank_from_opgg(&soup, html_doc),
            Ok(RankInfo {
                tier: "Challenger".into(),
                division: String::new(),
                lp: "1952".into(),
                ..RankInfo::default()
            })
        );
        assert_eq!(fetcher.parse_level_from_opgg(&soup, html_doc), "909");
    }

    #[test]
    fn parses_unranked_level_from_description() {
        let fetcher = RankFetcher::new();
        let soup =
            Html::parse_document(r#"<meta name="description" content="Faker#T 1 / Lv. 71"/>"#);
        assert_eq!(
            fetcher.parse_current_rank_from_opgg(&soup, ""),
            Ok(RankInfo {
                tier: "Unranked".into(),
                ..RankInfo::default()
            })
        );
        assert_eq!(fetcher.parse_level_from_opgg(&soup, ""), "71");
    }

    #[test]
    fn profile_without_standing_evidence_is_a_parse_error_not_unranked() {
        let soup = Html::parse_document(
            r#"<img src="profile_icons/profileIcon6.jpg"/><div><span>83</span></div>"#,
        );
        assert_eq!(
            RankFetcher::new().parse_current_rank_from_opgg(&soup, ""),
            Err(Reason::ProfileMissing)
        );
    }

    #[test]
    fn parses_last_season_history() {
        let payload = r#""season":"S2025 ","rank_entries":{"high_rank_info":{"tier":"challenger","lp":"1,255","tier_image_url":"","tier_mini_image_url":""},"rank_info":{"tier":"master","lp":"285","tier_image_url":"","tier_mini_image_url":""}}"#;
        let fetcher = RankFetcher::new();
        assert_eq!(
            fetcher.parse_last_season_from_opgg(payload),
            ("Challenger 1255LP".into(), "Master 285LP".into())
        );
    }

    #[test]
    fn missing_riot_id_requires_both_profiles_to_be_not_found() {
        use std::io::{BufRead, Write};
        let cases = [
            (404, 404, Some(true)),
            (403, 404, None),
            (404, 429, None),
            (503, 503, None),
            (404, 200, Some(false)),
            (200, 404, Some(false)),
            (200, 200, Some(false)),
        ];
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for (lol, tft, _) in cases {
                for status in [lol, tft] {
                    let (mut stream, _) = listener.accept().unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut reader = std::io::BufReader::new(&mut stream);
                    let mut header = String::new();
                    loop {
                        header.clear();
                        assert!(reader.read_line(&mut header).unwrap() > 0);
                        if header == "\r\n" {
                            break;
                        }
                    }
                    let body = r#"<meta name="description" content="Player / Lv. 83"><img src="profile_icons/profileIcon6.jpg">{"entry":{}}"#;
                    write!(stream, "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                }
            }
        });
        let fetcher = RankFetcher {
            renewal: Arc::default(),
            games: Arc::default(),
            shutdown: Arc::default(),
            client: reqwest::blocking::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
        };
        for (lol, tft, expected) in cases {
            let fetcher = RankFetcher {
                client: fetcher.client.clone(),
                renewal: Arc::default(),
                games: Arc::default(),
                shutdown: Arc::default(),
            };
            assert_eq!(
                fetcher
                    .fetch_profiles(
                        &format!("http://{address}/lol"),
                        &format!("http://{address}/tft"),
                        "kr",
                        RefreshMode::Manual
                    )
                    .riot_id_not_found,
                expected,
                "LoL={lol}, TFT={tft}"
            );
        }
        server.join().unwrap();
    }

    #[test]
    fn http_failures_log_only_categories_without_urls_or_bodies() {
        use std::io::{BufRead, Write};
        let account_id = "PRIVATE_ACCOUNT_ID_c514";
        let password = "PRIVATE_PASSWORD_6d92";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for status in [403, 429, 503, 200] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = std::io::BufReader::new(&mut stream);
                let mut header = String::new();
                loop {
                    header.clear();
                    assert!(reader.read_line(&mut header).unwrap() > 0);
                    if header == "\r\n" {
                        break;
                    }
                }
                let body = format!("{account_id}\n{password}");
                write!(stream, "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let fetcher = RankFetcher {
            renewal: Arc::default(),
            games: Arc::default(),
            shutdown: Arc::default(),
            client: reqwest::blocking::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
        };
        let url = format!("http://{address}/{account_id}?password={password}");
        let logs = logging::capture(|| {
            for _ in 0..4 {
                let fetcher = RankFetcher {
                    client: fetcher.client.clone(),
                    renewal: Arc::default(),
                    games: Arc::default(),
                    shutdown: Arc::default(),
                };
                let info = fetcher.fetch_rank_from_url(&url, "kr", RefreshMode::Manual);
                assert_eq!(info.tier, "Error");
                assert_eq!(info.riot_id_not_found, None);
            }
        });
        server.join().unwrap();
        for reason in [
            "http_forbidden",
            "http_rate_limited",
            "http_server",
            "profile_missing",
        ] {
            assert!(logs.contains(&format!("event=rank_fetch_failed reason={reason}")));
        }
        for secret in [account_id, password, &url] {
            assert!(!logs.contains(secret));
        }
    }
}
