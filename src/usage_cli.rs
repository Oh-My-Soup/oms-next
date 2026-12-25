//! Usage & provider quota inspection (`oms-next usage`).
//!
//! Aggregates durable local session counts, optional `oms-stats` USD/AIU rollups, and optional
//! `oms-auth` non-secret account pool / rate-limit cooldown metadata without ever revealing raw
//! secrets (`R19`, `CS-55`).

#![forbid(unsafe_code)]
#![expect(clippy::print_stdout, reason = "command line output")]

use std::path::Path;

use oms_admin::json_output::print_json;
use oms_storage_sqlite::SqliteSessionStore;
use serde::Serialize;

use crate::config::OmsResult;

#[derive(Debug, Serialize)]
struct AuthQuotaAccountSummary {
    provider: String,
    active_credentials: usize,
    total_credentials: usize,
}

#[derive(Debug, Serialize)]
struct StatsUsageSummary {
    turns: u64,
    input_tokens: u64,
    output_tokens: u64,
    cached_input_tokens: u64,
    reasoning_tokens: u64,
    total_cost_usd: String,
    total_aiu: String,
}

#[derive(Debug, Serialize)]
struct UsageCommandOutput {
    data_dir: String,
    stored_sessions: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_filter: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stats: Option<StatsUsageSummary>,
    auth_accounts: Vec<AuthQuotaAccountSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    notes: Vec<String>,
}

/// Inspect durable usage rollups and non-secret provider credential/quota status (`oms-next usage`).
pub fn run_usage_cmd(
    data_dir: &Path,
    provider_filter: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    let filter_norm = provider_filter
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_ascii_lowercase);

    let stored_sessions = count_stored_sessions(data_dir)?;
    let mut notes = Vec::new();
    let stats = load_stats_summary(data_dir, filter_norm.as_deref(), &mut notes);
    let auth_accounts = load_auth_account_summaries(data_dir, filter_norm.as_deref(), &mut notes);

    let output = UsageCommandOutput {
        data_dir: data_dir.display().to_string(),
        stored_sessions,
        provider_filter: filter_norm,
        stats,
        auth_accounts,
        notes,
    };

    if json_out {
        return print_json(&output);
    }

    println!("OMS Usage & Quota Summary:");
    println!("  data_dir        : {}", output.data_dir);
    println!("  stored_sessions : {}", output.stored_sessions);
    if let Some(ref provider) = output.provider_filter {
        println!("  provider_filter : {provider}");
    }
    if let Some(ref rollup) = output.stats {
        println!("\n◆ Token & Cost Rollups (`oms-stats`):");
        println!("  turns           : {}", rollup.turns);
        println!(
            "  input_tokens    : {} (cached: {})",
            rollup.input_tokens, rollup.cached_input_tokens
        );
        println!(
            "  output_tokens   : {} (reasoning: {})",
            rollup.output_tokens, rollup.reasoning_tokens
        );
        println!("  estimated_cost  : {}", rollup.total_cost_usd);
        println!("  normalized_aiu  : {}", rollup.total_aiu);
    }
    if !output.auth_accounts.is_empty() {
        println!("\n◆ Provider Accounts (`oms-auth`, non-secret):");
        for acct in &output.auth_accounts {
            println!(
                "  {:<18} active={}/{}",
                acct.provider, acct.active_credentials, acct.total_credentials
            );
        }
    }
    for note in &output.notes {
        println!("  note: {note}");
    }
    Ok(())
}

fn count_stored_sessions(data_dir: &Path) -> OmsResult<usize> {
    const PAGE_SIZE: usize = 10_000;
    let db_path = data_dir.join("sessions.sqlite");
    if !db_path.is_file() {
        return Ok(0);
    }
    let store = SqliteSessionStore::open(&db_path)
        .map_err(|error| format!("failed opening `{}`: {error}", db_path.display()))?;
    let mut offset = 0usize;
    let mut total = 0usize;
    loop {
        let page = store
            .list_sessions(PAGE_SIZE, offset)
            .map_err(|error| format!("failed counting stored sessions: {error}"))?;
        let count = page.len();
        total = total.saturating_add(count);
        if count < PAGE_SIZE {
            break;
        }
        offset = offset.saturating_add(count);
    }
    Ok(total)
}

#[cfg(feature = "stats")]
fn load_stats_summary(
    data_dir: &Path,
    provider_filter: Option<&str>,
    notes: &mut Vec<String>,
) -> Option<StatsUsageSummary> {
    let db_path = data_dir.join(oms_stats::DEFAULT_STATS_DB_FILENAME);
    if !db_path.is_file() {
        notes.push(format!(
            "No stats database found yet at `{}`.",
            db_path.display()
        ));
        return None;
    }
    let store = match oms_stats::StatsStore::open(&db_path) {
        Ok(store) => store,
        Err(error) => {
            notes.push(format!("Could not open stats database: {error}"));
            return None;
        }
    };
    let mut filter = oms_stats::StatsFilter::default();
    if let Some(provider) = provider_filter {
        if let Ok(key) = oms_stats::ProviderKey::new(provider) {
            filter.provider = Some(key);
        }
    }
    match store.query_overall(&filter) {
        Ok(rollup) => Some(StatsUsageSummary {
            turns: rollup.turn_count,
            input_tokens: u64::try_from(rollup.input_tokens).unwrap_or(u64::MAX),
            output_tokens: u64::try_from(rollup.output_tokens).unwrap_or(u64::MAX),
            cached_input_tokens: u64::try_from(rollup.cached_input_tokens).unwrap_or(u64::MAX),
            reasoning_tokens: u64::try_from(rollup.reasoning_tokens).unwrap_or(u64::MAX),
            total_cost_usd: oms_stats::format_micro_usd(rollup.cost.total_micro_usd, 4),
            total_aiu: oms_stats::format_nano_aiu(rollup.aiu.normalized_nano_aiu, 2),
        }),
        Err(error) => {
            notes.push(format!("Could not query stats rollup: {error}"));
            None
        }
    }
}

#[cfg(not(feature = "stats"))]
fn load_stats_summary(
    _data_dir: &Path,
    _provider_filter: Option<&str>,
    notes: &mut Vec<String>,
) -> Option<StatsUsageSummary> {
    notes.push(
        "Enable the `stats` module (`oms-next module enable stats --apply`) for cross-session USD/AIU rollups."
            .to_owned(),
    );
    None
}

#[cfg(feature = "auth")]
fn load_auth_account_summaries(
    data_dir: &Path,
    provider_filter: Option<&str>,
    notes: &mut Vec<String>,
) -> Vec<AuthQuotaAccountSummary> {
    use std::collections::BTreeMap;

    if !data_dir.join("agent.db").is_file() {
        return Vec::new();
    }
    let store = match crate::auth::open_credential_store(data_dir, None) {
        Ok(store) => store,
        Err(error) => {
            notes.push(format!("Could not inspect auth credential store: {error}"));
            return Vec::new();
        }
    };
    let provider_id = match provider_filter {
        Some(raw) => match oms_auth::ProviderId::new(raw) {
            Ok(id) => Some(id),
            Err(error) => {
                notes.push(format!("Ignored invalid provider filter `{raw}`: {error}"));
                return Vec::new();
            }
        },
        None => None,
    };
    let records = match store.list_metadata(provider_id.as_ref()) {
        Ok(records) => records,
        Err(error) => {
            notes.push(format!("Could not list auth accounts: {error}"));
            return Vec::new();
        }
    };
    let mut by_provider: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for rec in records {
        let entry = by_provider
            .entry(rec.provider.as_str().to_owned())
            .or_insert((0, 0));
        entry.0 = entry.0.saturating_add(1);
        entry.1 = entry.1.saturating_add(1);
    }
    by_provider
        .into_iter()
        .map(|(provider, (active, total))| AuthQuotaAccountSummary {
            provider,
            active_credentials: active,
            total_credentials: total,
        })
        .collect()
}

#[cfg(not(feature = "auth"))]
fn load_auth_account_summaries(
    _data_dir: &Path,
    _provider_filter: Option<&str>,
    notes: &mut Vec<String>,
) -> Vec<AuthQuotaAccountSummary> {
    notes.push(
        "Enable the `auth` module (`oms-next module enable auth --apply`) for encrypted multi-account quota inspection."
            .to_owned(),
    );
    Vec::new()
}
