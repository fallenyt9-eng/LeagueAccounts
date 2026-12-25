use serde::{Deserialize, Serialize};

/// One League account tracked by the application.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Account {
    pub account_id: String,
    pub name: String,
    /// Set only when both OP.GG profiles report that the saved Riot ID is missing.
    #[serde(default)]
    pub riot_id_not_found: bool,
    pub region: String,
    pub region_display: String,
    /// Passwords are never written to the normal accounts file. They are kept
    /// in Windows Credential Manager and only held here while the app runs.
    #[serde(skip_serializing, default)]
    pub password: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_tier")]
    pub tier: String,
    #[serde(default)]
    pub division: String,
    #[serde(default)]
    pub lp: String,
    #[serde(default)]
    pub level: String,
    /// Ranked Solo/Duo wins and losses from the OP.GG profile description.
    #[serde(default)]
    pub ranked_stats: Option<RankedStats>,
    /// None until the Flex section has been read successfully.
    #[serde(default)]
    pub flex: Option<FlexRank>,
    /// Flex has independent freshness because its section can fail to parse
    /// while the rest of the LoL profile is still readable.
    #[serde(default)]
    pub flex_provenance: Option<RankProvenance>,
    /// Recent LoL games in source order, newest first.
    #[serde(default)]
    pub recent_games: Vec<RecentGame>,
    /// Recent Ranked Flex games, separate from the default Solo/Duo history.
    #[serde(default)]
    pub flex_recent_games: Vec<RecentGame>,
    #[serde(default = "default_history")]
    pub reached_last_season: String,
    #[serde(default = "default_history")]
    pub finished_last_season: String,
    /// Teamfight Tactics ranked standing for the same Riot account.
    #[serde(default)]
    pub tft: TftRank,
    /// LoL source freshness; TFT has its own independent fetch state.
    #[serde(default)]
    pub rank_provenance: Option<RankProvenance>,
    #[serde(default)]
    pub tft_provenance: Option<RankProvenance>,
    /// Product locale the game should start in, independent of `region`.
    /// `None` leaves Riot's own choice untouched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
    /// Skip Riot's "update your profile" flow at sign-in. VN accounts are
    /// blocked by the region's identity provider: Riot waits for a domain the
    /// tool patches out of `hosts`, retries until its internal limit, then
    /// continues. With the patch in place this flag makes the wait worthwhile
    /// instead of showing a login that never completes.
    #[serde(default)]
    pub skip_profile_update: bool,
    /// League suspension Riot reported at the last sign-in through the app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ban: Option<Ban>,
    /// Whether Riot reported a verified phone number (required for Clash) at
    /// the last sign-in or Riot Client check. `None` when not checked yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone_verified: Option<bool>,
    /// Rank decay the League client last reported for this account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decay: Option<Decay>,
}

/// A League suspension read from Riot's account information.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Ban {
    /// Unix milliseconds when the suspension ends; `None` when permanent.
    pub until: Option<u64>,
}

impl Ban {
    pub fn active(&self, now_millis: u64) -> bool {
        self.until.is_none_or(|until| until > now_millis)
    }
}

/// When the signed-in League client reported a queue's banked days.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DecayObservation {
    /// Unix milliseconds the countdown starts from: when the client first
    /// reported these banked days, or reported a ranked game since.
    pub read_at: u64,
    /// Unix milliseconds when the client last reported these banked days.
    /// 0 in a reading saved before this was kept.
    #[serde(default)]
    pub seen_at: u64,
    /// Ranked Solo/Duo and Flex games played at the time of this reading.
    #[serde(default)]
    pub games: Option<u32>,
}

impl DecayObservation {
    pub fn games_played_before(self, later: Self) -> bool {
        matches!((self.games, later.games), (Some(before), Some(after)) if before != after)
    }
}

/// Banked days before each ranked queue starts losing LP to inactivity.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Decay {
    /// The observation shared by both queues, or the Solo/Duo observation
    /// when the queues were last read separately.
    #[serde(flatten)]
    pub observation: DecayObservation,
    /// Banked days last reported for Solo/Duo.
    pub solo: Option<u32>,
    /// Banked days last reported for Flex.
    pub flex: Option<u32>,
    /// How many days the Flex rank can keep losing LP once out of banked days
    /// before it surely drops below Diamond, from the tier, division and LP the
    /// client reported. Nothing but the client reports a Flex rank, so the
    /// interface stops trusting the count after that. `None` in older saves.
    #[serde(default)]
    pub flex_decay_limit: Option<u32>,
    /// Flex's own observation when it differs from Solo/Duo's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flex_observation: Option<DecayObservation>,
}

impl Decay {
    pub fn flex_observation(self) -> DecayObservation {
        self.flex_observation.unwrap_or(self.observation)
    }
}

/// Ranked TFT standing: the current set and the previous set's final rank.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TftRank {
    #[serde(default = "default_tier")]
    pub tier: String,
    #[serde(default)]
    pub division: String,
    #[serde(default)]
    pub lp: String,
    #[serde(default = "default_history")]
    pub last_set: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RankedStats {
    pub wins: u32,
    pub losses: u32,
    pub win_rate: u8,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FlexRank {
    pub tier: String,
    pub division: String,
    pub lp: String,
    pub last_season: String,
    pub ranked_stats: Option<RankedStats>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RecentGame {
    pub champion: String,
    pub icon_url: String,
    pub won: bool,
}

/// Only HTTPS champion portraits hosted under OP.GG's static asset path are accepted.
pub fn is_valid_champion_icon_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    parsed.scheme() == "https"
        && parsed.host_str() == Some("opgg-static.akamaized.net")
        && parsed.port().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.path().starts_with("/meta/images/lol/")
        && !parsed.path().split('/').any(|segment| segment == "..")
}

impl Default for TftRank {
    fn default() -> Self {
        Self {
            tier: default_tier(),
            division: String::new(),
            lp: String::new(),
            last_set: default_history(),
        }
    }
}

impl TftRank {
    pub fn error() -> Self {
        Self {
            tier: "Error".to_owned(),
            division: String::new(),
            lp: String::new(),
            last_set: "...".to_owned(),
        }
    }
}

fn default_tier() -> String {
    "Unranked".to_owned()
}

fn default_history() -> String {
    "N/A".to_owned()
}

impl Account {
    pub fn key(&self) -> AccountKey {
        AccountKey {
            account_id: self.account_id.clone(),
            region: self.region.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AccountKey {
    pub account_id: String,
    pub region: String,
}

/// Values returned by the rank provider.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RankInfo {
    /// `None` when a lookup cannot verify the Riot ID (for example a timeout).
    pub riot_id_not_found: Option<bool>,
    pub tier: String,
    pub division: String,
    pub lp: String,
    pub level: String,
    pub ranked_stats: Option<RankedStats>,
    /// None preserves saved Flex data on an unreadable or missing section.
    pub flex: Option<FlexRank>,
    /// None when Flex freshness was not updated by this fetch.
    pub flex_provenance: Option<RankProvenance>,
    /// None means history could not be read; Some(empty) is a successful empty result.
    pub recent_games: Option<Vec<RecentGame>>,
    /// None preserves saved Flex history when its queue lookup fails.
    pub flex_recent_games: Option<Vec<RecentGame>>,
    pub reached_last_season: String,
    pub finished_last_season: String,
    /// `None` when the TFT profile could not be fetched.
    pub tft: Option<TftRank>,
    pub provenance: Option<RankProvenance>,
    pub tft_provenance: Option<RankProvenance>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Freshness {
    Fresh,
    Stale,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RankFetchError {
    ProfileNotFound,
    RateLimited,
    ProviderUnavailable,
    ParsingFailed,
    Forbidden,
    Timeout,
    RenewalFailed,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct RankProvenance {
    pub source: String,
    /// Unix milliseconds; never substitute fetch time for source update time.
    pub fetched_at: Option<u64>,
    pub source_updated_at: Option<u64>,
    pub freshness: Freshness,
    /// Unix milliseconds after which a fresh source turns stale.
    pub fresh_until: Option<u64>,
    pub renewal_attempted: bool,
    pub renewal_succeeded: bool,
    pub error: Option<RankFetchError>,
}

impl RankInfo {
    pub fn unranked() -> Self {
        Self {
            riot_id_not_found: None,
            tier: "Unranked".to_owned(),
            division: String::new(),
            lp: String::new(),
            level: String::new(),
            reached_last_season: "Unranked".to_owned(),
            finished_last_season: "Unranked".to_owned(),
            tft: Some(TftRank::default()),
            ..Self::default()
        }
    }

    pub fn error() -> Self {
        Self {
            riot_id_not_found: None,
            tier: "Error".to_owned(),
            division: String::new(),
            lp: String::new(),
            level: String::new(),
            reached_last_season: "...".to_owned(),
            finished_last_season: "...".to_owned(),
            tft: None,
            ..Self::default()
        }
    }

    pub fn apply_to(&self, account: &mut Account) {
        // Accounts saved before provenance existed have a level from a past fetch.
        let fetched_before = account.rank_provenance.is_some() || !account.level.is_empty();
        let tft_fetched_before = fetched_before || account.tft_provenance.is_some();
        // League and TFT sources advance independently. A result whose known
        // source time is older than what the account already records cannot
        // roll that path back, but it must not discard the other path's result.
        if !source_is_older(self.provenance.as_ref(), account.rank_provenance.as_ref()) {
            if let Some(not_found) = self.riot_id_not_found {
                account.riot_id_not_found = not_found;
                if not_found {
                    account.flex = None;
                    account.recent_games.clear();
                    account.flex_recent_games.clear();
                }
            }
            // A failed request must not replace the last known standing with
            // Unranked.
            if self.tier != "Error" || self.riot_id_not_found == Some(true) {
                account.tier = if self.tier.is_empty() {
                    "Unranked".to_owned()
                } else {
                    self.tier.clone()
                };
                account.division = self.division.clone();
                account.lp = self.lp.clone();
                account.level = self.level.clone();
                account.ranked_stats = self.ranked_stats.clone();
                if let Some(games) = &self.recent_games {
                    account.recent_games = games.clone();
                }
                account.reached_last_season = if self.reached_last_season.is_empty() {
                    "N/A".to_owned()
                } else {
                    self.reached_last_season.clone()
                };
                account.finished_last_season = if self.finished_last_season.is_empty() {
                    "N/A".to_owned()
                } else {
                    self.finished_last_season.clone()
                };
            } else if !fetched_before && (account.tier.is_empty() || account.tier == "Unranked")
            {
                // No successful fetch yet: show Error rather than an invented
                // standing.
                account.tier = "Error".to_owned();
            }
            if self.tier == "Error" && self.provenance.is_none() {
                let provenance = account
                    .rank_provenance
                    .get_or_insert_with(RankProvenance::default);
                provenance.error = Some(RankFetchError::ProviderUnavailable);
                provenance.freshness = Freshness::Stale;
            } else {
                account.rank_provenance = self.provenance.clone();
            }
        }
        if !source_is_older(self.flex_provenance.as_ref(), account.flex_provenance.as_ref()) {
            if let Some(flex) = &self.flex { account.flex = Some(flex.clone()); }
            if let Some(games) = &self.flex_recent_games { account.flex_recent_games = games.clone(); }
            if let Some(provenance) = &self.flex_provenance {
                account.flex_provenance = Some(provenance.clone());
            } else if self.flex.is_some() {
                if let Some(provenance) = &self.provenance { account.flex_provenance = Some(provenance.clone()); }
            }
        }
        if !source_is_older(self.tft_provenance.as_ref(), account.tft_provenance.as_ref()) {
            if let Some(tft) = &self.tft {
                account.tft = tft.clone();
            } else if !tft_fetched_before && account.tft.tier == "Unranked" {
                account.tft = TftRank::error();
            }
            if self.tft.is_none() && self.tft_provenance.is_none() {
                let provenance = account
                    .tft_provenance
                    .get_or_insert_with(RankProvenance::default);
                provenance.error = Some(RankFetchError::ProviderUnavailable);
                provenance.freshness = Freshness::Stale;
            } else {
                account.tft_provenance = self.tft_provenance.clone();
            }
        }
    }
}

/// True only when both sides publish an update time and the incoming result is
/// earlier. Unknown times keep the existing error-retention rules.
fn source_is_older(
    incoming: Option<&RankProvenance>,
    existing: Option<&RankProvenance>,
) -> bool {
    match (
        incoming.and_then(|provenance| provenance.source_updated_at),
        existing.and_then(|provenance| provenance.source_updated_at),
    ) {
        (Some(incoming), Some(existing)) => incoming < existing,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn riot_id_not_found_clears_saved_flex_and_recent_games() {
        let mut account = Account {
            tier: "Diamond".into(),
            flex: Some(FlexRank {
                tier: "Platinum".into(),
                division: "II".into(),
                lp: "40".into(),
                last_season: "Gold I".into(),
                ranked_stats: None,
            }),
            recent_games: vec![RecentGame {
                champion: "Zeri".into(),
                icon_url: "https://opgg-static.akamaized.net/meta/images/lol/16.20.1/champion/Zeri.png".into(),
                won: true,
            }],
            flex_recent_games: vec![RecentGame {
                champion: "Varus".into(),
                icon_url: "https://opgg-static.akamaized.net/meta/images/lol/16.20.1/champion/Varus.png".into(),
                won: false,
            }],
            ..Default::default()
        };
        RankInfo {
            riot_id_not_found: Some(true),
            ..RankInfo::error()
        }
        .apply_to(&mut account);
        assert!(account.riot_id_not_found);
        assert_eq!(account.flex, None);
        assert!(account.recent_games.is_empty());
        assert!(account.flex_recent_games.is_empty());
    }

    #[test]
    fn champion_icon_url_validation_rejects_disallowed_origins_and_traversal() {
        assert!(is_valid_champion_icon_url(
            "https://opgg-static.akamaized.net/meta/images/lol/16.20.1/champion/Zeri.png"
        ));
        for rejected in [
            "data:image/svg+xml,<svg></svg>",
            "https://evil.example/meta/images/lol/16.20.1/champion/Zeri.png",
            "http://opgg-static.akamaized.net/meta/images/lol/16.20.1/champion/Zeri.png",
            "https://opgg-static.akamaized.net:8443/meta/images/lol/16.20.1/champion/Zeri.png",
            "https://user@opgg-static.akamaized.net/meta/images/lol/16.20.1/champion/Zeri.png",
            "https://opgg-static.akamaized.net/meta/images/lol/../profile_icons/1.png",
            "/league/ranks/iron.png",
            "portrait.png",
        ] {
            assert!(!is_valid_champion_icon_url(rejected), "should reject {rejected}");
        }
    }

    #[test]
    fn flex_and_solo_results_advance_independently() {
        let provenance = |time| Some(RankProvenance { source_updated_at: Some(time), ..Default::default() });
        let flex = |tier: &str| FlexRank {
            tier: tier.into(), division: String::new(), lp: String::new(),
            last_season: String::new(), ranked_stats: None,
        };
        let mut account = Account {
            tier: "Gold".into(),
            flex: Some(flex("Diamond")),
            rank_provenance: provenance(2_000),
            flex_provenance: provenance(1_000),
            ..Default::default()
        };
        RankInfo {
            tier: "Bronze".into(),
            flex: Some(flex("Master")),
            provenance: provenance(1_000),
            flex_provenance: provenance(2_000),
            ..Default::default()
        }.apply_to(&mut account);
        assert_eq!(account.tier, "Gold");
        assert_eq!(account.flex.as_ref().unwrap().tier, "Master");
        RankInfo {
            tier: "Platinum".into(),
            flex: Some(flex("Iron")),
            provenance: provenance(3_000),
            flex_provenance: provenance(1_000),
            ..Default::default()
        }.apply_to(&mut account);
        assert_eq!(account.tier, "Platinum");
        assert_eq!(account.flex.as_ref().unwrap().tier, "Master");
    }

    #[test]
    fn successful_profile_without_history_clears_stats_but_keeps_recent_games() {
        let saved = Account {
            ranked_stats: Some(RankedStats {
                wins: 47,
                losses: 33,
                win_rate: 59,
            }),
            recent_games: vec![RecentGame {
                champion: "Zeri".into(),
                icon_url: "https://example.test/Zeri.png".into(),
                won: true,
            }],
            flex_recent_games: vec![RecentGame {
                champion: "Varus".into(),
                icon_url: "https://example.test/Varus.png".into(),
                won: false,
            }],
            ..Default::default()
        };
        let mut account = saved.clone();
        RankInfo {
            tier: "Diamond".into(),
            ..Default::default()
        }
        .apply_to(&mut account);
        assert_eq!(account.ranked_stats, None);
        assert_eq!(account.recent_games, saved.recent_games);
        assert_eq!(account.flex_recent_games, saved.flex_recent_games);
    }

    #[test]
    fn failed_profile_refresh_keeps_saved_ranked_stats() {
        let saved_stats = RankedStats {
            wins: 47,
            losses: 33,
            win_rate: 59,
        };
        let mut account = Account {
            ranked_stats: Some(saved_stats.clone()),
            tier: "Diamond".into(),
            ..Default::default()
        };

        RankInfo::error().apply_to(&mut account);

        assert_eq!(account.ranked_stats, Some(saved_stats));
        assert_eq!(account.tier, "Diamond");
    }

    #[test]
    fn unreadable_flex_keeps_saved_rank_but_marks_only_flex_stale() {
        let saved_flex = FlexRank {
            tier: "Gold".into(),
            division: "II".into(),
            lp: "40".into(),
            last_season: "Silver I".into(),
            ranked_stats: None,
        };
        let fresh_profile = RankProvenance {
            source: "OP.GG".into(),
            freshness: Freshness::Fresh,
            fetched_at: Some(100),
            source_updated_at: Some(100),
            ..Default::default()
        };
        let stale_flex = RankProvenance {
            source: "OP.GG".into(),
            freshness: Freshness::Stale,
            error: Some(RankFetchError::ParsingFailed),
            ..Default::default()
        };
        let mut account = Account {
            tier: "Gold".into(),
            flex: Some(saved_flex.clone()),
            flex_provenance: Some(fresh_profile.clone()),
            ..Default::default()
        };

        RankInfo {
            tier: "Platinum".into(),
            provenance: Some(fresh_profile.clone()),
            flex_provenance: Some(stale_flex.clone()),
            ..Default::default()
        }
        .apply_to(&mut account);

        assert_eq!(account.flex, Some(saved_flex));
        assert_eq!(account.tier, "Platinum");
        assert_eq!(account.rank_provenance, Some(fresh_profile));
        assert_eq!(account.flex_provenance, Some(stale_flex));
    }

    fn fetched_account(lol_time: Option<u64>, tft_time: Option<u64>) -> Account {
        Account {
            tier: "Diamond".into(),
            division: "I".into(),
            lp: "10".into(),
            level: "200".into(),
            reached_last_season: "Diamond".into(),
            finished_last_season: "Diamond".into(),
            tft: TftRank {
                tier: "Diamond".into(),
                division: "I".into(),
                lp: "20".into(),
                last_set: "Set 10".into(),
            },
            rank_provenance: Some(RankProvenance {
                source: "OP.GG".into(),
                source_updated_at: lol_time,
                ..RankProvenance::default()
            }),
            tft_provenance: Some(RankProvenance {
                source: "OP.GG".into(),
                source_updated_at: tft_time,
                ..RankProvenance::default()
            }),
            ..Account::default()
        }
    }

    fn timestamped_provenance(time: Option<u64>) -> Option<RankProvenance> {
        Some(RankProvenance {
            source: "OP.GG".into(),
            source_updated_at: time,
            ..RankProvenance::default()
        })
    }

    #[test]
    fn newer_league_source_updates_while_older_tft_is_ignored() {
        let mut account = fetched_account(Some(1_000), Some(2_000));
        let info = RankInfo {
            tier: "Gold".into(),
            provenance: timestamped_provenance(Some(2_000)),
            tft: Some(TftRank {
                tier: "Gold".into(),
                ..TftRank::default()
            }),
            tft_provenance: timestamped_provenance(Some(1_000)),
            ..RankInfo::default()
        };

        info.apply_to(&mut account);

        assert_eq!(account.tier, "Gold");
        assert_eq!(
            account
                .rank_provenance
                .as_ref()
                .and_then(|provenance| provenance.source_updated_at),
            Some(2_000)
        );
        assert_eq!(account.tft.tier, "Diamond");
        assert_eq!(
            account
                .tft_provenance
                .as_ref()
                .and_then(|provenance| provenance.source_updated_at),
            Some(2_000)
        );
    }

    #[test]
    fn older_league_source_is_ignored_while_newer_tft_updates() {
        let mut account = fetched_account(Some(2_000), Some(1_000));
        let info = RankInfo {
            tier: "Gold".into(),
            provenance: timestamped_provenance(Some(1_000)),
            tft: Some(TftRank {
                tier: "Gold".into(),
                ..TftRank::default()
            }),
            tft_provenance: timestamped_provenance(Some(2_000)),
            ..RankInfo::default()
        };

        info.apply_to(&mut account);

        assert_eq!(account.tier, "Diamond");
        assert_eq!(
            account
                .rank_provenance
                .as_ref()
                .and_then(|provenance| provenance.source_updated_at),
            Some(2_000)
        );
        assert_eq!(account.tft.tier, "Gold");
        assert_eq!(
            account
                .tft_provenance
                .as_ref()
                .and_then(|provenance| provenance.source_updated_at),
            Some(2_000)
        );
    }

    #[test]
    fn unknown_source_times_keep_error_retention() {
        let mut account = fetched_account(Some(2_000), Some(2_000));

        RankInfo::error().apply_to(&mut account);

        assert_eq!(account.tier, "Diamond");
        assert_eq!(
            account
                .rank_provenance
                .as_ref()
                .and_then(|provenance| provenance.error),
            Some(RankFetchError::ProviderUnavailable)
        );
        assert_eq!(account.tft.tier, "Diamond");
        assert_eq!(
            account
                .tft_provenance
                .as_ref()
                .and_then(|provenance| provenance.error),
            Some(RankFetchError::ProviderUnavailable)
        );
    }
}
