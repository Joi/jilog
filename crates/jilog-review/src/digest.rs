//! Digest rendering and the top-level run_review orchestrator.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use chrono::{NaiveDate, DateTime, Utc};
use rust_decimal::Decimal;

use crate::detectors::MAX_ERROR_MESSAGE_LENGTH;
use crate::detectors::{
    detect_corrections, detect_deferrals, detect_errors,
    detect_p0_alerts, detect_workarounds,
};
use crate::error::JilogReviewError;
use crate::signal_ledger::{
    assign_ids, ledger_path, render_path, scanned_path, KindCounts, LedgerCounts, SignalLedger,
};
use crate::health::detect_health_patterns;
use crate::reader::{ProcessedSessions, Reader, RetrySessions, TranscriptHandle, RETRY_LOOKBACK_CAP_DAYS};
use crate::signal::{Correction, DeferralSignal, ErrorSignal, PatternSignal, Signal, Workaround};
use crate::tracker::{IssueRef, Tracker, signal_title};
use crate::util::{python_repr, truncate_with_marker};


// ---------------------------------------------------------------------------
// Public data types
// ---------------------------------------------------------------------------

/// Arguments for run_review.
pub struct ReviewArgs {
    /// Only process transcripts modified at-or-after this timestamp.
    pub since: DateTime<Utc>,
    /// Directory where the markdown digest is written.
    pub digest_dir: PathBuf,
    /// Path to the processed-sessions dedup file (None = no dedup).
    pub processed_file: Option<PathBuf>,
    /// Date stamp embedded in the digest filename and frontmatter.
    pub date: NaiveDate,
    /// If true, skip writing files and creating issues.
    pub dry_run: bool,
    /// If true (and not dry_run), create issues in the tracker.
    pub create_issues: bool,
    /// Archive spend from `agentsview usage daily`, fetched by the caller
    /// (the CLI) before the run; None when agentsview is not configured or
    /// was unavailable. Rendered as the digest's "Archive spend" block.
    pub archive_spend: Option<crate::archive_spend::ArchiveSpend>,
    /// Expired rows and unreadable registers from the configured
    /// environment-workaround registers, checked by the caller against
    /// `date` (jibot-code#x9k9); None when no register is configured.
    /// Rendered under P0 Alerts and counted in `p0_count`.
    pub workaround_check: Option<crate::workaround_register::WorkaroundCheck>,
    /// The commit of the jilog build running this review, written to the
    /// digest frontmatter as `jilog_commit:` so a reader of the digest can
    /// tell a stale binary (jibot-code#gtqd); None writes no line.
    pub build_commit: Option<String>,
}

/// Result of a run_review call.
pub struct DigestReport {
    pub date: NaiveDate,
    pub corrections: Vec<Correction>,
    pub errors: Vec<ErrorSignal>,
    pub workarounds: Vec<Workaround>,
    pub deferrals: Vec<DeferralSignal>,
    /// Health patterns from readers with an event stream (see [`crate::health`]).
    pub patterns: Vec<PatternSignal>,
    pub p0_alerts: HashMap<String, BTreeSet<String>>,
    /// Aggregated spend across sessions that reported stats; None when no
    /// scanned session carried usage data.
    pub spend: Option<SpendSummary>,
    /// The archive spend block (agentsview), echoed from `ReviewArgs`.
    pub archive_spend: Option<crate::archive_spend::ArchiveSpend>,
    /// The workaround-register check, echoed from `ReviewArgs` on the same
    /// terms as `archive_spend`.
    pub workaround_check: Option<crate::workaround_register::WorkaroundCheck>,
    /// Per-persona/channel rollup for fleet sessions (handles that carried a
    /// persona). Keyed `persona@channel` (or bare persona when the channel is
    /// unknown). Empty when only coding sessions were scanned.
    pub personas: BTreeMap<String, PersonaCounts>,
    pub digest_path: PathBuf,
    pub created_issues: Vec<IssueRef>,
    pub sessions_scanned: usize,
    /// Count of tracker create() calls that failed this run. The sessions
    /// those signals came from are NOT persisted as processed, so the next
    /// run rescans and retries them (jilog#1dvk).
    pub tracker_failures: usize,
    /// Signals detected among the sessions this run scanned, new and
    /// already counted alike (jilog#1xmf). `None` when the run keeps no
    /// signal ledger (no processed file); then the lists above are
    /// everything detected.
    pub detected: Option<KindCounts>,
    /// The window total: counted signals the ledger first saw on a run dated on or after
    /// the window start, plus this run's new ones (jilog#1xmf). `None`
    /// without a ledger.
    pub in_window: Option<KindCounts>,
    /// The "classifier degenerate" alarm for this run's detected signals
    /// ([`degenerate_classifier_alert`], jibot-code#chk5), or None. The
    /// digest lists it under P0 Alerts and counts it in `p0_count`.
    pub classifier_degenerate: Option<String>,
}

/// Sessions and signal counts for one persona@channel key.
///
/// The map key is display-only (channel names are free-form group names and
/// may themselves contain `@`); consumers parsing the JSON rollup should
/// read the `persona`/`channel` fields, not split the key.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct PersonaCounts {
    /// Which bot (the un-ambiguous form of the map key's left side).
    pub persona: String,
    /// Which group/surface; None when the agent has no registered channel.
    pub channel: Option<String>,
    /// Sessions scanned under this key (including sessions with no signals,
    /// so digests can say a bot needed no corrections).
    pub sessions: usize,
    pub corrections: usize,
    pub errors: usize,
    pub workarounds: usize,
    pub deferrals: usize,
    pub patterns: usize,
    /// Summed token usage across this key's sessions. Cell transcripts
    /// carry tokens but no cost field, so the fleet rollup is tokens-first
    /// (jilog#2hwm).
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Summed known cost when transcripts carried `cost_usd`; None
    /// otherwise — jilog keeps no price tables by design, so tokens never
    /// get converted to dollars here. Serialized as a decimal string like
    /// the other `*_usd` JSON fields.
    #[serde(serialize_with = "ser_opt_decimal_str")]
    pub cost_usd: Option<Decimal>,
}

impl PersonaCounts {
    fn signal_total(&self) -> usize {
        self.corrections + self.errors + self.workarounds + self.deferrals + self.patterns
    }

    fn has_usage(&self) -> bool {
        self.input_tokens > 0 || self.output_tokens > 0 || self.cost_usd.is_some()
    }
}

/// Serialize `Option<Decimal>` as an optional decimal STRING, matching the
/// `role_costs_usd` / `model_costs_usd` convention in the review JSON.
fn ser_opt_decimal_str<S: serde::Serializer>(
    v: &Option<Decimal>,
    s: S,
) -> Result<S::Ok, S::Error> {
    match v {
        Some(d) => s.serialize_some(&d.to_string()),
        None => s.serialize_none(),
    }
}

/// Display key for a fleet session: `persona@channel`, or bare persona when
/// the channel is unknown. None for coding sessions (no persona). Display-
/// only — see [`PersonaCounts`] for the parseable form. Both parts are
/// sanitized for Markdown code spans, since channel names are free-form
/// group names (a backtick would close the span; a newline would break the
/// bullet line and could inject digest structure).
fn persona_key(persona: &Option<String>, channel: &Option<String>) -> Option<String> {
    let persona = sanitize_display(persona.as_deref()?);
    Some(match channel.as_deref() {
        Some(channel) => format!("{}@{}", persona, sanitize_display(channel)),
        None => persona,
    })
}

/// Make a free-form persona/channel fragment safe for a single-line
/// Markdown code span: backticks become apostrophes, control characters
/// (incl. newlines) become spaces. The raw values stay available on the
/// signals and [`PersonaCounts`] fields.
fn sanitize_display(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '`' => '\'',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect()
}

/// Convert the tuple-keyed rollup into the display-keyed map exposed on
/// [`DigestReport`]. Distinct (persona, channel) pairs whose display keys
/// collide (an `@` inside a persona/channel name) stay separate: later
/// entries get a ` (2)`, ` (3)`, … suffix. The `persona`/`channel` fields
/// inside each [`PersonaCounts`] remain the parseable truth.
fn display_keyed_personas(
    personas: BTreeMap<(String, Option<String>), PersonaCounts>,
) -> BTreeMap<String, PersonaCounts> {
    let mut display: BTreeMap<String, PersonaCounts> = BTreeMap::new();
    for ((persona, channel), counts) in personas {
        let base = persona_key(&Some(persona), &channel).expect("persona is always present");
        let mut key = base.clone();
        let mut n = 2;
        while display.contains_key(&key) {
            key = format!("{} ({})", base, n);
            n += 1;
        }
        display.insert(key, counts);
    }
    display
}

/// Spend observed across the scanned sessions, aggregated from each
/// reader's [`crate::reader::SessionStats`].
///
/// jilog reports spend it observed in session files; it does not fetch
/// prices, maintain rate tables, or reconcile with provider billing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpendSummary {
    /// Sum of all known session costs; None when no session carried a cost
    /// (e.g. only unpriced models ran).
    pub total_cost_usd: Option<Decimal>,
    /// Sessions that reported usage stats at all.
    pub sessions_with_stats: usize,
    /// Subset of those whose calls carried `cost_usd`.
    pub sessions_with_cost: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Role → summed cost. Root sessions (no role suffix) are keyed "(root)".
    pub role_costs: BTreeMap<String, Decimal>,
    /// Model → summed cost.
    pub model_costs: BTreeMap<String, Decimal>,
}

// ---------------------------------------------------------------------------
// run_review — top-level orchestrator
// ---------------------------------------------------------------------------

/// Top-level orchestrator:
/// iterate readers → discover transcripts → load messages (+ events) →
/// run detectors → dedup against tracker → create issues → render digest.
pub fn run_review(
    readers: &[Box<dyn Reader>],
    tracker: &dyn Tracker,
    args: &ReviewArgs,
) -> Result<DigestReport, JilogReviewError> {
    let mut all_corrections: Vec<Correction> = Vec::new();
    let mut all_errors: Vec<ErrorSignal> = Vec::new();
    let mut all_workarounds: Vec<Workaround> = Vec::new();
    let mut all_deferrals: Vec<DeferralSignal> = Vec::new();
    let mut all_patterns: Vec<PatternSignal> = Vec::new();
    let mut sessions_scanned: usize = 0;
    let mut created_issues: Vec<IssueRef> = Vec::new();
    let mut spend = SpendSummary::default();
    // session_id → known session cost, for recurrence annotations.
    let mut session_costs: HashMap<String, Decimal> = HashMap::new();
    // (persona, channel) → sessions + signal counts (fleet sessions only).
    // Keyed on the tuple so distinct pairs never fold together even when
    // their display keys collide; display keys are derived at the end.
    let mut personas: BTreeMap<(String, Option<String>), PersonaCounts> = BTreeMap::new();

    // Load processed-sessions dedup file if configured.
    let mut processed: Option<ProcessedSessions> = match &args.processed_file {
        Some(path) => Some(ProcessedSessions::load(path)?),
        None => None,
    };

    // Retry sidecar (jilog#1dvk): sessions whose tracker ops failed last run
    // were unmarked, but discovery is bounded by `since` — without widening
    // the window back to the oldest pending retry, a daily job would never
    // rediscover them. Capped so a permanently failing session cannot grow
    // the scan window without bound.
    // The sidecar name APPENDS to the processed filename (a.txt ->
    // a.txt.retry, a.log -> a.log.retry) so independent review jobs with
    // distinct --processed-file values can never share a sidecar — an
    // extension REPLACEMENT would collapse a.txt and a.log onto one file
    // (fresheyes 2026-08-26 round 4).
    let retry_file = args.processed_file.as_ref().map(|p| {
        let name = p
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| "processed-sessions".to_string());
        p.with_file_name(format!("{}.retry", name))
    });
    let pending_retries = match &retry_file {
        Some(path) => RetrySessions::load(path)?,
        None => RetrySessions::empty(),
    };
    // Signal ledger and render sidecar (jilog#1xmf), both beside the
    // processed file; without one there is no ledger and nothing changes.
    let ledger_file = args.processed_file.as_ref().map(|p| ledger_path(p));
    let render_file = args.processed_file.as_ref().map(|p| render_path(p));
    let mut ledger: Option<SignalLedger> = match &ledger_file {
        Some(p) => Some(SignalLedger::load(p)?),
        None => None,
    };
    let pending_render = match &render_file {
        Some(p) => RetrySessions::load(p)?,
        None => RetrySessions::empty(),
    };
    // Scan watermarks (jibot-code#w3x1): a Claude Code transcript is one
    // file that grows for as long as the session runs, often for days. With
    // the processed file alone, a session was read once, on the first night
    // it was seen, and every turn typed after that was never read: the
    // nightly reported no corrections for weeks while long interactive
    // sessions held them.
    let scanned_file = args.processed_file.as_ref().map(|p| scanned_path(p));
    let scanned_before = match &scanned_file {
        Some(p) => RetrySessions::load(p)?,
        None => RetrySessions::empty(),
    };
    // One pending set: `.retry` entries (failed creates) and `.render`
    // entries (signals no written digest has rendered) widen discovery,
    // pass the in-window filter and count as pending for the same-date
    // preservation test alike.
    let oldest_pending = match (pending_retries.min_modified(), pending_render.min_modified()) {
        (Some(a), Some(b)) => Some(std::cmp::min(a, b)),
        (a, b) => a.or(b),
    };
    let effective_since = match oldest_pending {
        Some(oldest) => {
            let widened = std::cmp::min(args.since, oldest - chrono::Duration::seconds(1));
            let floor = args.since - chrono::Duration::days(RETRY_LOOKBACK_CAP_DAYS);
            let clamped = std::cmp::max(widened, floor);
            if clamped < args.since {
                tracing::info!(
                    "retry queue pending: widening discovery window from {} to {}",
                    args.since, clamped
                );
            }
            clamped
        }
        None => args.since,
    };
    // session_id → transcript modified time for sessions scanned this run,
    // recorded so failed sessions can be written to the retry sidecar.
    let mut scanned_modified: HashMap<String, chrono::DateTime<chrono::Utc>> = HashMap::new();
    let pending_ids: HashSet<String> = pending_retries
        .entries()
        .keys()
        .chain(pending_render.entries().keys())
        .cloned()
        .collect();
    // Dedupe keys scanned this run, and session id → key for the sessions
    // whose key differs from their id (jilog#heyg): one session seen through
    // two readers (raw transcript + archive) is scanned once, and an unmark
    // for a failed session clears its alias too.
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut aliases: HashMap<String, String> = HashMap::new();
    // Processed sessions scanned again because their transcript grew. Their
    // usage was folded into spend on the first scan, and their signals
    // already counted are not fed to the P0 alarm again.
    let mut rescanned: HashSet<String> = HashSet::new();
    // Processed sessions given their first watermark this run.
    let mut baselined: HashSet<String> = HashSet::new();

    for reader in readers {
        let handles = match reader.discover(effective_since) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("reader '{}' discover failed: {}", reader.name(), e);
                continue;
            }
        };

        for handle in handles {
            // The widened portion of the window exists ONLY to rediscover
            // pending retries — an unrelated transcript older than the
            // caller's `since` must not be backfilled by it (fresheyes
            // 2026-08-26 round 3).
            if handle.modified < args.since && !pending_ids.contains(&handle.session_id) {
                continue;
            }

            // One session, two readers: the first reader in config order
            // wins; the later copy is skipped by its dedupe key, in-run and
            // across runs via the processed file.
            let key = reader.dedupe_key(&handle);
            if seen_keys.contains(&key) {
                continue;
            }
            // Skip an already-processed session (by id or by key) unless
            // its transcript changed after the scan that processed it.
            // Only the reader that processed a session rescans it: ledger
            // identities carry the reader's own session id, so a copy seen
            // through another reader (raw rollout, then the archive) would
            // count its history again under the other id. A session another
            // reader processed is skipped, as before.
            let (rescan, baseline) = match processed {
                Some(ref ps) if ps.contains(&handle.session_id) => {
                    match scan_state(&scanned_before, &handle.session_id, handle.modified) {
                        // Pending in `.retry` or `.render`: read again
                        // though unchanged, still as a rescan.
                        ScanState::Unchanged if pending_ids.contains(&handle.session_id) => (true, false),
                        ScanState::Unchanged => {
                            // The session is this reader's: a later reader
                            // must not take it up this run.
                            seen_keys.insert(key.clone());
                            continue;
                        }
                        ScanState::Grown => (true, false),
                        ScanState::NoWatermark => (true, true),
                    }
                }
                Some(ref ps) if ps.contains(&key) => continue,
                _ => (false, false),
            };

            let messages = match reader.load(&handle) {
                Ok(msgs) => msgs,
                Err(e) => {
                    tracing::warn!("reader '{}' load failed for {}: {}", reader.name(), handle.session_id, e);
                    continue;
                }
            };

            // Optional richer event stream for health-pattern detection;
            // Ok(None) means the reader has messages only.
            let events = match reader.load_events(&handle) {
                Ok(evts) => evts.unwrap_or_default(),
                Err(e) => {
                    tracing::warn!(
                        "reader '{}' load_events failed for {}: {}",
                        reader.name(), handle.session_id, e
                    );
                    Vec::new()
                }
            };

            if messages.is_empty() && events.is_empty() && rescan {
                // Its usage was counted on the first scan; only the new
                // watermark needs recording.
                if baseline {
                    baselined.insert(handle.session_id.clone());
                } else {
                    sessions_scanned += 1;
                    rescanned.insert(handle.session_id.clone());
                }
                scanned_modified.insert(handle.session_id.clone(), handle.modified);
                seen_keys.insert(key.clone());
                if key != handle.session_id {
                    aliases.insert(handle.session_id.clone(), key.clone());
                }
                continue;
            }
            if messages.is_empty() && events.is_empty() {
                // Nothing to run detectors on — but a reader may still
                // report usage for the session (fresheyes 2026-08-26 round
                // 4). Count it so the spend totals and persona rollup stay
                // complete; skip it entirely only when there are no stats
                // either.
                match reader.load_stats(&handle) {
                    Ok(Some(stats)) => {
                        fold_session_stats(
                            &mut spend,
                            &mut session_costs,
                            &mut personas,
                            &handle,
                            &stats,
                            true,
                        );
                        sessions_scanned += 1;
                        scanned_modified.insert(handle.session_id.clone(), handle.modified);
                        seen_keys.insert(key.clone());
                        if key != handle.session_id {
                            aliases.insert(handle.session_id.clone(), key.clone());
                        }
                        if let Some(ref mut ps) = processed {
                            ps.mark(&handle.session_id);
                            if key != handle.session_id {
                                ps.mark(&key);
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(e) => tracing::warn!(
                        "reader '{}' load_stats failed for {}: {}",
                        reader.name(), handle.session_id, e
                    ),
                }
                continue;
            }

            // One correction detector for chat and coding sessions alike:
            // corrective language is required everywhere (jilog#1xmf).
            let mut corrections = detect_corrections(&messages, &handle.session_id);
            let mut errors = detect_errors(&messages, &handle.session_id);
            let mut workarounds = detect_workarounds(&messages, &handle.session_id);
            let mut deferrals = detect_deferrals(&messages, &handle.session_id);
            let mut patterns = detect_health_patterns(&events, &handle.session_id);

            // Processed before watermarks existed: the turns it holds now
            // are weeks of history, most never read. Record them in the
            // ledger as counted and filed, without rendering or filing, and
            // give the session a watermark; what it grows by from here on is
            // read as new. Replaying the history would put weeks of signals,
            // undated, into one night's digest (jibot-code#w3x1).
            if baseline {
                if let Some(ref mut led) = ledger {
                    let signals: Vec<Signal> = corrections
                        .drain(..)
                        .map(Signal::Correction)
                        .chain(errors.drain(..).map(Signal::Error))
                        .chain(workarounds.drain(..).map(Signal::Workaround))
                        .chain(deferrals.drain(..).map(Signal::Deferral))
                        .chain(patterns.drain(..).map(Signal::Pattern))
                        .collect();
                    for id in assign_ids(&signals) {
                        led.mark_counted(&id, args.date, None);
                        led.mark_filed(&id, args.date, None);
                    }
                }
                baselined.insert(handle.session_id.clone());
                scanned_modified.insert(handle.session_id.clone(), handle.modified);
                seen_keys.insert(key.clone());
                if key != handle.session_id {
                    aliases.insert(handle.session_id.clone(), key.clone());
                }
                continue;
            }

            let seat = reader.seat(&handle);
            for signal in &mut corrections {
                signal.seat.clone_from(&seat);
            }
            for signal in &mut errors {
                signal.seat.clone_from(&seat);
            }
            for signal in &mut workarounds {
                signal.seat.clone_from(&seat);
            }
            for signal in &mut deferrals {
                signal.seat.clone_from(&seat);
            }
            for signal in &mut patterns {
                signal.seat.clone_from(&seat);
            }

            // Archive readers know which agent and machine produced the
            // session; local readers leave both None (jilog#heyg).
            let agent = reader.agent(&handle);
            let machine = reader.machine(&handle);
            for signal in &mut corrections {
                signal.agent.clone_from(&agent);
                signal.machine.clone_from(&machine);
            }
            for signal in &mut errors {
                signal.agent.clone_from(&agent);
                signal.machine.clone_from(&machine);
            }
            for signal in &mut workarounds {
                signal.agent.clone_from(&agent);
                signal.machine.clone_from(&machine);
            }
            for signal in &mut deferrals {
                signal.agent.clone_from(&agent);
                signal.machine.clone_from(&machine);
            }
            for signal in &mut patterns {
                signal.agent.clone_from(&agent);
                signal.machine.clone_from(&machine);
            }

            // Stamp fleet dimensions onto this session's signals and fold
            // counts into the persona rollup.
            if let Some(persona) = handle.persona.clone() {
                for c in &mut corrections {
                    c.persona.clone_from(&handle.persona);
                    c.channel.clone_from(&handle.channel);
                }
                for e in &mut errors {
                    e.persona.clone_from(&handle.persona);
                    e.channel.clone_from(&handle.channel);
                }
                for w in &mut workarounds {
                    w.persona.clone_from(&handle.persona);
                    w.channel.clone_from(&handle.channel);
                }
                for d in &mut deferrals {
                    d.persona.clone_from(&handle.persona);
                    d.channel.clone_from(&handle.channel);
                }
                for p in &mut patterns {
                    p.persona.clone_from(&handle.persona);
                    p.channel.clone_from(&handle.channel);
                }
                let counts = personas
                    .entry((persona.clone(), handle.channel.clone()))
                    .or_insert_with(|| PersonaCounts {
                        persona,
                        channel: handle.channel.clone(),
                        ..Default::default()
                    });
                counts.sessions += 1;
                counts.corrections += corrections.len();
                counts.errors += errors.len();
                counts.workarounds += workarounds.len();
                counts.deferrals += deferrals.len();
                counts.patterns += patterns.len();
            }

            all_corrections.extend(corrections);
            all_errors.extend(errors);
            all_workarounds.extend(workarounds);
            all_deferrals.extend(deferrals);
            all_patterns.extend(patterns);

            // Optional usage/spend stats; Ok(None) means the source format
            // carries no usage data. A load_stats error is deliberately a
            // warning, not a retry: the session's SIGNALS were already
            // extracted and (if enabled) filed — re-queuing the whole
            // session to recover advisory usage numbers would repeat
            // tracker operations for observability data. A rescan skips
            // them: the first scan folded the session's usage already.
            match if rescan { Ok(None) } else { reader.load_stats(&handle) } {
                Ok(Some(stats)) => fold_session_stats(
                    &mut spend,
                    &mut session_costs,
                    &mut personas,
                    &handle,
                    &stats,
                    false,
                ),
                Ok(None) => {}
                Err(e) => tracing::warn!(
                    "reader '{}' load_stats failed for {}: {}",
                    reader.name(), handle.session_id, e
                ),
            }

            sessions_scanned += 1;
            scanned_modified.insert(handle.session_id.clone(), handle.modified);
            seen_keys.insert(key.clone());
            if key != handle.session_id {
                aliases.insert(handle.session_id.clone(), key.clone());
            }
            if rescan {
                rescanned.insert(handle.session_id.clone());
            }

            if let Some(ref mut ps) = processed {
                ps.mark(&handle.session_id);
                if key != handle.session_id {
                    ps.mark(&key);
                }
            }
        }
    }

    // P0 alerts and the persona rollup cover everything detected this run,
    // seen or new: P0 is a standing alarm (jilog#1xmf). The exception is a
    // session rescanned only because its transcript grew: its errors
    // already counted were in the alarm on an earlier night, and feeding
    // them again every night the session runs would keep a P0 alive on old
    // errors (jibot-code#w3x1). Without a ledger nothing is rescanned.
    let mut p0_input: Option<Vec<ErrorSignal>> = None;

    // Ledger split (jilog#1xmf): a signal without the counted flag is NEW
    // and is rendered; a signal without the filed flag is offered to the
    // tracker. The `all_*` lists hold only new signals from here on.
    let mut ledger_counts: Option<LedgerCounts> = None;
    let mut new_ids: Vec<String> = Vec::new();
    let mut new_sessions: HashSet<String> = HashSet::new();
    let mut to_offer: Option<Vec<(Signal, String)>> = None;
    let mut new_modified: Vec<Option<DateTime<Utc>>> = Vec::new();
    if let Some(ref mut led) = ledger {
        let detected = KindCounts {
            corrections: all_corrections.len(),
            errors: all_errors.len(),
            workarounds: all_workarounds.len(),
            deferrals: all_deferrals.len(),
            patterns: all_patterns.len(),
        };
        let signals: Vec<Signal> = all_corrections
            .drain(..)
            .map(Signal::Correction)
            .chain(all_errors.drain(..).map(Signal::Error))
            .chain(all_workarounds.drain(..).map(Signal::Workaround))
            .chain(all_deferrals.drain(..).map(Signal::Deferral))
            .chain(all_patterns.drain(..).map(Signal::Pattern))
            .collect();
        let ids = assign_ids(&signals);
        let mut offer = Vec::new();
        // New signals from sessions in the review window (modified at or
        // after the caller's `since`, not the widened discovery start).
        let mut new_in_window = KindCounts::default();
        let mut already_counted = KindCounts::default();
        let mut p0_errors = Vec::new();
        for (signal, id) in signals.into_iter().zip(ids) {
            if let Signal::Error(e) = &signal {
                if !rescanned.contains(&e.session_id) || !led.is_counted(&id) {
                    p0_errors.push(e.clone());
                }
            }
            let modified = scanned_modified.get(signal.session_id()).copied();
            // A signal counted before its session grew keeps the time it
            // was counted at: it happened then, and restamping it would
            // pull a long session's history into every window it stays
            // active in (jibot-code#w3x1).
            let grown_and_counted = rescanned.contains(signal.session_id()) && led.is_counted(&id);
            if let (Some(m), false) = (modified, grown_and_counted) {
                led.note_session(&id, m);
            }
            if !led.is_filed(&id) {
                offer.push((signal.clone(), id.clone()));
            }
            if led.is_counted(&id) {
                already_counted.add(signal.kind());
                continue;
            }
            new_sessions.insert(signal.session_id().to_string());
            if modified.is_some_and(|m| m >= args.since) {
                new_in_window.add(signal.kind());
            }
            new_ids.push(id);
            new_modified.push(modified);
            match signal {
                Signal::Correction(c) => all_corrections.push(c),
                Signal::Error(e) => all_errors.push(e),
                Signal::Workaround(w) => all_workarounds.push(w),
                Signal::Deferral(d) => all_deferrals.push(d),
                Signal::Pattern(p) => all_patterns.push(p),
            }
        }
        to_offer = Some(offer);
        p0_input = Some(p0_errors);
        // The window is the review's own: sessions modified at or after the
        // caller's `since`, including ones the processed file skipped.
        ledger_counts = Some(LedgerCounts::new(led, args.since, detected, &new_in_window, already_counted));
    }
    let p0_alerts = detect_p0_alerts(p0_input.as_deref().unwrap_or(&all_errors));
    let spend = if spend.sessions_with_stats > 0 { Some(spend) } else { None };
    let personas = display_keyed_personas(personas);

    // Week-over-week cost annotation: a signal whose title was ALREADY open
    // in the tracker before this run is a recurrence. Annotate it with the
    // summed cost of the sessions it occurred in during this run, when that
    // cost is known. Snapshot must happen before the create loop below adds
    // this run's new filings.
    let recurrence_costs: HashMap<String, String> = if args.dry_run || session_costs.is_empty() {
        HashMap::new()
    } else {
        let pre_open_titles: HashSet<String> = match tracker.list_open() {
            Ok(list) => list.into_iter().map(|i| i.title).collect(),
            Err(e) => {
                tracing::warn!("tracker.list_open failed (no recurrence annotations): {}", e);
                HashSet::new()
            }
        };
        let all_signals = all_corrections
            .iter()
            .map(|c| Signal::Correction(c.clone()))
            .chain(all_errors.iter().map(|e| Signal::Error(e.clone())))
            .chain(all_workarounds.iter().map(|w| Signal::Workaround(w.clone())))
            .chain(all_patterns.iter().map(|p| Signal::Pattern(p.clone())));
        recurrence_cost_annotations(all_signals, &pre_open_titles, &session_costs)
    };

    // Create issues if requested; build index keyed by signal_title for
    // bidirectional digest annotations (improvement 4). Failures are
    // remembered per-session: those sessions are unmarked below so the next
    // run rescans and retries them instead of silently dropping the signals
    // (jilog#1dvk).
    let mut issue_index: HashMap<String, IssueRef> = HashMap::new();
    let mut failed_sessions: HashSet<String> = HashSet::new();
    let mut tracker_failures: usize = 0;
    let mut filed_ids: Vec<(String, Option<DateTime<Utc>>)> = Vec::new();
    if args.create_issues && !args.dry_run {
        // With a ledger, every signal not yet filed — new or already
        // counted — is offered; without one, everything detected, as before.
        let signals: Vec<(Signal, Option<String>)> = match to_offer.take() {
            Some(offer) => offer.into_iter().map(|(s, id)| (s, Some(id))).collect(),
            None => all_corrections
                .iter()
                .map(|c| Signal::Correction(c.clone()))
                .chain(all_errors.iter().map(|e| Signal::Error(e.clone())))
                .chain(all_workarounds.iter().map(|w| Signal::Workaround(w.clone())))
                .chain(all_deferrals.iter().map(|d| Signal::Deferral(d.clone())))
                .chain(all_patterns.iter().map(|p| Signal::Pattern(p.clone())))
                .map(|s| (s, None))
                .collect(),
        };
        for (signal, id) in signals {
            match tracker.create(&signal) {
                Ok(issue_ref) => {
                    if let Some(id) = id {
                        // A signal counted before its session grew keeps
                        // its time when it is filed later, as in the ledger
                        // split above (jibot-code#w3x1).
                        let keep_time = rescanned.contains(signal.session_id())
                            && ledger.as_ref().is_some_and(|l| l.is_counted(&id));
                        let modified = if keep_time {
                            None
                        } else {
                            scanned_modified.get(signal.session_id()).copied()
                        };
                        filed_ids.push((id, modified));
                    }
                    // Deferrals are deliberately excluded from digest
                    // annotations (no issue_index entry), matching the
                    // pre-refactor per-kind loops.
                    if !matches!(signal, Signal::Deferral(_)) {
                        issue_index.insert(signal_title(&signal), issue_ref.clone());
                    }
                    created_issues.push(issue_ref);
                }
                Err(e) => {
                    tracker_failures += 1;
                    failed_sessions.insert(signal.session_id().to_string());
                    tracing::warn!("tracker.create failed: {}", e);
                }
            }
        }
        if tracker_failures > 0 {
            tracing::warn!(
                "{} tracker create failure(s) across {} session(s); those sessions stay unprocessed and retry next run",
                tracker_failures,
                failed_sessions.len()
            );
        }
    }

    // Render and write digest.
    let date_str = args.date.format("%Y-%m-%d").to_string();
    let digest_path = crate::util::digest_file_path(&args.digest_dir, &date_str);

    // Preserve an earlier-written digest for the same date when this run
    // has nothing new to record. Without this, a mid-day re-run that sees
    // only already-processed sessions (sessions_scanned == 0) would
    // overwrite the populated digest with an empty one. The signal lists
    // only contain THIS run's findings, not the prior run's, so we have
    // no way to "merge" — skipping the write is the conservative choice.
    //
    // A retry-only run (every scanned session was pending in `.retry` or
    // `.render`) must also not overwrite an existing same-date digest: the
    // first run's digest already recorded everything else, and rewriting it
    // with just the retried subset would delete the rest (fresheyes
    // 2026-08-26 round 3; `.render` joins the set under jilog#1xmf). Computed
    // before any write, because the sidecars below depend on it.
    //
    // The same holds for a run that read only sessions it had read before,
    // because they grew or got their first watermark: the earlier digest
    // already rendered what they held, and any new signal they hold stays
    // in `.render` for the next written digest (jibot-code#w3x1).
    let retry_only_run = sessions_scanned > 0
        && scanned_modified.keys().all(|sid| {
            pending_ids.contains(sid) || rescanned.contains(sid) || baselined.contains(sid)
        });
    let should_write = !args.dry_run
        && !(digest_path.exists() && (sessions_scanned == 0 || retry_only_run));

    // Write order (jilog#1xmf, spec "Write order and failure"):
    //   1. `.retry`, then `.render` with every session holding a new signal
    //      — the durable intent, so a later failure cannot strand them;
    //   2. ledger: `filed` marks, before anything else can fail;
    //   3. digest;
    //   4. only if the digest was written: ledger `counted` marks, then
    //      `.render` without the sessions that digest rendered;
    //   5. processed file, unmarking every session still in `.render`.
    // Persist the retry sidecar BEFORE the fallible digest and
    // processed-file writes: if either of those errors out, the pending
    // failures are already durably recorded and the run's early return
    // cannot lose them (fresheyes 2026-08-26 round 4).
    let creates_attempted = args.create_issues;
    let mut unresolved_pending: Vec<String> = Vec::new();
    let mut render_entries: HashMap<String, chrono::DateTime<chrono::Utc>> = HashMap::new();
    if !args.dry_run {
        let mut new_retry_entries: HashMap<String, chrono::DateTime<chrono::Utc>> =
            HashMap::new();
        let gc_floor = args.since - chrono::Duration::days(RETRY_LOOKBACK_CAP_DAYS);
        for (sid, ts) in pending_retries.entries() {
            if *ts < gc_floor {
                // Past the lookback cap it can never be rediscovered —
                // carrying it forever would only pin the widened window.
                // Drop LOUDLY: these signals are permanently lost.
                tracing::warn!(
                    "retry entry {} aged past the {}-day lookback cap — dropping; its unfiled signals are lost",
                    sid, RETRY_LOOKBACK_CAP_DAYS
                );
                continue;
            }
            let scanned = scanned_modified.contains_key(sid);
            let resolved =
                scanned && creates_attempted && !failed_sessions.contains(sid);
            if !resolved {
                new_retry_entries.insert(sid.clone(), *ts);
                if scanned {
                    unresolved_pending.push(sid.clone());
                }
            }
        }
        for sid in &failed_sessions {
            if let Some(m) = scanned_modified.get(sid) {
                new_retry_entries.insert(sid.clone(), *m);
            }
        }
        if let Some(rf) = &retry_file {
            RetrySessions::save_entries(rf, &new_retry_entries)?;
        }

        if let Some(rf) = &render_file {
            // An older `.render` entry resolves once a run scans its
            // session: either nothing in it is new any more, or it is in
            // `new_sessions` below and leaves at step 4 when the digest is
            // written.
            for (sid, ts) in pending_render.entries() {
                if *ts < gc_floor {
                    tracing::warn!(
                        "render entry {} aged past the {}-day lookback cap — dropping; its unrendered signals are lost",
                        sid, RETRY_LOOKBACK_CAP_DAYS
                    );
                    continue;
                }
                if !scanned_modified.contains_key(sid) {
                    render_entries.insert(sid.clone(), *ts);
                }
            }
            for sid in &new_sessions {
                if let Some(m) = scanned_modified.get(sid) {
                    render_entries.insert(sid.clone(), *m);
                }
            }
            RetrySessions::save_entries(rf, &render_entries)?;
        }

        // Step 2: filing is recorded before anything else can fail, so a
        // later failure never leads to a second create.
        if let (Some(led), Some(lf)) = (ledger.as_mut(), ledger_file.as_ref()) {
            for (id, modified) in &filed_ids {
                led.mark_filed(id, args.date, *modified);
            }
            led.save(lf, args.date)?;
        }
    }

    if should_write {
        write_digest(
            &date_str,
            &all_corrections,
            &all_errors,
            &all_workarounds,
            &all_deferrals,
            &all_patterns,
            &p0_alerts,
            spend.as_ref(),
            args.archive_spend.as_ref(),
            &recurrence_costs,
            &args.digest_dir,
            &issue_index,
            &personas,
            ledger_counts.as_ref(),
            args.workaround_check.as_ref(),
            args.build_commit.as_deref(),
        )?;

        // Step 4: the digest rendering the new signals is on disk.
        if let (Some(led), Some(lf)) = (ledger.as_mut(), ledger_file.as_ref()) {
            for (id, modified) in new_ids.iter().zip(&new_modified) {
                led.mark_counted(id, args.date, *modified);
            }
            led.save(lf, args.date)?;
        }
        if let Some(rf) = &render_file {
            render_entries.retain(|sid, _| !new_sessions.contains(sid));
            RetrySessions::save_entries(rf, &render_entries)?;
        }
    }

    // A preserved same-date digest still gets this run's register check:
    // its register lines are replaced in place, the session findings kept
    // (jibot-code#x9k9 review).
    if !should_write && !args.dry_run && digest_path.exists() {
        if let Some(w) = &args.workaround_check {
            let existing = std::fs::read_to_string(&digest_path)?;
            let refreshed = refresh_workaround_block(&existing, w);
            if refreshed != existing {
                crate::reader::write_atomic(&digest_path, &refreshed)?;
            }
        }
    }

    // Persist processed-sessions (jilog#1dvk): the retry sidecar above
    // already recorded pending failures durably; here the failed and
    // still-pending scanned sessions are unmarked so the next
    // create-enabled run rescans them. A pending retry counted as RESOLVED
    // only when this run actually attempted its tracker operations and none
    // failed (fresheyes rounds 2+4). Sessions still in `.render` are
    // unmarked too: their new signals are not in any written digest yet
    // (jilog#1xmf).
    if !args.dry_run {
        if let (Some(ps), Some(pf)) = (processed.as_mut(), args.processed_file.as_ref()) {
            // Unmark the alias too: with the id-or-key skip above, a stale
            // key line would silently drop the retry (jilog#heyg).
            for sid in failed_sessions
                .iter()
                .chain(unresolved_pending.iter())
                .chain(render_entries.keys())
            {
                // A rescanned session stays processed: the pending entry
                // brings it back next run as a rescan, so its spend is not
                // folded again and its old signals keep their times
                // (jibot-code#w3x1).
                if rescanned.contains(sid) {
                    continue;
                }
                ps.unmark(sid);
                if let Some(alias) = aliases.get(sid) {
                    ps.unmark(alias);
                }
            }
            ps.save(pf)?;
        }
        if let Some(sf) = &scanned_file {
            let entries = next_scan_watermarks(scanned_before.entries(), &scanned_modified);
            RetrySessions::save_entries(sf, &entries)?;
        }
    }

    let classifier_degenerate = degenerate_classifier_alert(
        ledger_counts.as_ref().map(|lc| &lc.detected).unwrap_or(&KindCounts {
            corrections: all_corrections.len(),
            errors: all_errors.len(),
            workarounds: all_workarounds.len(),
            deferrals: all_deferrals.len(),
            patterns: all_patterns.len(),
        }),
    );

    Ok(DigestReport {
        date: args.date,
        corrections: all_corrections,
        errors: all_errors,
        workarounds: all_workarounds,
        deferrals: all_deferrals,
        patterns: all_patterns,
        p0_alerts,
        spend,
        // Echoed only when the digest carrying it was written (or nothing is
        // written at all, in a dry run): a same-date rerun that preserved an
        // earlier digest must not report a block that file does not have.
        archive_spend: if should_write || args.dry_run {
            args.archive_spend.clone()
        } else {
            None
        },
        // The register check does not depend on which sessions were
        // scanned: a preserved digest has its register lines refreshed
        // above, so the check is always echoed.
        workaround_check: args.workaround_check.clone(),
        personas,
        digest_path,
        created_issues,
        sessions_scanned,
        tracker_failures,
        detected: ledger_counts.as_ref().map(|lc| lc.detected.clone()),
        in_window: ledger_counts.map(|lc| lc.in_window),
        classifier_degenerate,
    })
}

// ---------------------------------------------------------------------------
// render_digest — byte-for-byte compatible with opsctl (unaffected lines)
// ---------------------------------------------------------------------------

/// Render a learning-digest markdown string.
///
/// Output format is byte-compatible with the Python script and opsctl for
/// lines where no issue was filed. Consumers that grep these digests depend
/// on this exact format.
///
/// When `issue_index` contains an entry for a signal (keyed by its
/// `signal_title`), the bullet line for that signal is annotated with
/// ` (→ backend#N)` before the trailing newline. Lines for signals without
/// a matching IssueRef are byte-identical to the pre-improvement-4 output.
#[allow(clippy::too_many_arguments)]
pub fn render_digest(
    date: &str,
    corrections: &[Correction],
    errors: &[ErrorSignal],
    workarounds: &[Workaround],
    deferrals: &[DeferralSignal],
    patterns: &[PatternSignal],
    p0_alerts: &HashMap<String, BTreeSet<String>>,
    spend: Option<&SpendSummary>,
    archive_spend: Option<&crate::archive_spend::ArchiveSpend>,
    recurrence_costs: &HashMap<String, String>,
    issue_index: &HashMap<String, IssueRef>,
    personas: &BTreeMap<String, PersonaCounts>,
) -> String {
    render_digest_full(
        date, corrections, errors, workarounds, deferrals, patterns, p0_alerts, spend,
        archive_spend, recurrence_costs, issue_index, personas, None, None,
    )
}

/// [`render_digest`] with the signal-ledger counts (jilog#1xmf). With
/// `detected`, the per-kind header lines count NEW signals and
/// `signals_detected`/`*_detected` lines count everything detected among
/// the sessions this run scanned; the persona heading says "(detected)".
/// With `None` the output is byte-identical to [`render_digest`].
#[allow(clippy::too_many_arguments)]
pub fn render_digest_full(
    date: &str,
    corrections: &[Correction],
    errors: &[ErrorSignal],
    workarounds: &[Workaround],
    deferrals: &[DeferralSignal],
    patterns: &[PatternSignal],
    p0_alerts: &HashMap<String, BTreeSet<String>>,
    spend: Option<&SpendSummary>,
    archive_spend: Option<&crate::archive_spend::ArchiveSpend>,
    recurrence_costs: &HashMap<String, String>,
    issue_index: &HashMap<String, IssueRef>,
    personas: &BTreeMap<String, PersonaCounts>,
    ledger_counts: Option<&LedgerCounts>,
    workaround_check: Option<&crate::workaround_register::WorkaroundCheck>,
) -> String {
    let detected = ledger_counts.map(|lc| &lc.detected);
    let signals =
        corrections.len() + errors.len() + workarounds.len() + deferrals.len() + patterns.len();
    let mut buf = String::new();
    buf.push_str("---\n");
    buf.push_str(&format!("date: {}\n", date));
    buf.push_str(&format!("signals_captured: {}\n", signals));
    let workaround_alerts = workaround_check.map_or(0, |w| w.alert_count());
    let degenerate = degenerate_classifier_alert(detected.unwrap_or(&KindCounts {
        corrections: corrections.len(),
        errors: errors.len(),
        workarounds: workarounds.len(),
        deferrals: deferrals.len(),
        patterns: patterns.len(),
    }));
    let extra_alerts = workaround_alerts + usize::from(degenerate.is_some());
    buf.push_str(&format!("p0_count: {}\n", p0_alerts.len() + extra_alerts));
    buf.push_str(&format!("corrections: {}\n", corrections.len()));
    buf.push_str(&format!("errors: {}\n", errors.len()));
    buf.push_str(&format!("workarounds: {}\n", workarounds.len()));
    buf.push_str(&format!("deferrals: {}\n", deferrals.len()));
    buf.push_str(&format!("patterns: {}\n", patterns.len()));
    if let Some(d) = detected {
        buf.push_str(&format!("signals_detected: {}\n", d.total()));
        buf.push_str(&format!("corrections_detected: {}\n", d.corrections));
        buf.push_str(&format!("errors_detected: {}\n", d.errors));
        buf.push_str(&format!("workarounds_detected: {}\n", d.workarounds));
        buf.push_str(&format!("deferrals_detected: {}\n", d.deferrals));
        buf.push_str(&format!("patterns_detected: {}\n", d.patterns));
    }
    // Detected minus new: signals the ledger already held as counted (an
    // earlier digest's, or a baseline's history). Without these lines a reader of the header took
    // `corrections_detected: 10` beside `corrections_in_window: 0` for ten
    // dropped corrections (jibot-code#24jm).
    if let Some(a) = ledger_counts.map(|lc| &lc.already_counted) {
        buf.push_str(&format!("signals_already_counted: {}\n", a.total()));
        buf.push_str(&format!("corrections_already_counted: {}\n", a.corrections));
        buf.push_str(&format!("errors_already_counted: {}\n", a.errors));
        buf.push_str(&format!("workarounds_already_counted: {}\n", a.workarounds));
        buf.push_str(&format!("deferrals_already_counted: {}\n", a.deferrals));
        buf.push_str(&format!("patterns_already_counted: {}\n", a.patterns));
    }
    if let Some(w) = ledger_counts.map(|lc| &lc.in_window) {
        buf.push_str(&format!("signals_in_window: {}\n", w.total()));
        buf.push_str(&format!("corrections_in_window: {}\n", w.corrections));
        buf.push_str(&format!("errors_in_window: {}\n", w.errors));
        buf.push_str(&format!("workarounds_in_window: {}\n", w.workarounds));
        buf.push_str(&format!("deferrals_in_window: {}\n", w.deferrals));
        buf.push_str(&format!("patterns_in_window: {}\n", w.patterns));
    }
    if let Some(w) = workaround_check {
        buf.push_str(&format!("workarounds_standing: {}\n", w.standing));
        buf.push_str(&format!("workarounds_expired: {}\n", w.expired.len()));
        buf.push_str(&format!("workaround_register_problems: {}\n", w.problems.len()));
    }
    buf.push_str("---\n\n");

    buf.push_str(&format!("# Learning Digest — {}\n\n", date));

    // P0 Alerts
    buf.push_str("## P0 Alerts\n\n");
    if p0_alerts.is_empty() && extra_alerts == 0 {
        buf.push_str("_No P0 alerts._\n\n");
    } else {
        let mut tools: Vec<&String> = p0_alerts.keys().collect();
        tools.sort();
        for tool in tools {
            let sessions = &p0_alerts[tool];
            let session_list: Vec<&str> = sessions.iter().map(|s| s.as_str()).collect();
            buf.push_str(&format!(
                "- **P0 ALERT**: `{}` failed in {} distinct sessions: {}\n",
                tool,
                sessions.len(),
                session_list.join(", ")
            ));
        }
        if let Some(message) = &degenerate {
            buf.push_str(&format!("- **P0 ALERT**: {message}\n"));
        }
        if let Some(w) = workaround_check {
            render_workaround_alerts(&mut buf, w);
        }
        buf.push('\n');
    }

    // Corrections
    buf.push_str("## Corrections\n\n");
    if corrections.is_empty() {
        buf.push_str("_No corrections detected._\n\n");
    } else {
        for c in corrections {
            let annotation = line_annotations(
                issue_index,
                recurrence_costs,
                &signal_title(&Signal::Correction(c.clone())),
            );
            buf.push_str(&format!(
                "- {}`{}` — {}{}\n",
                dims_prefix(&c.persona, &c.channel, &c.seat, &c.agent, &c.machine),
                c.session_id,
                python_repr(&c.context),
                annotation
            ));
        }
        buf.push('\n');
    }

    // Errors
    buf.push_str("## Errors\n\n");
    if errors.is_empty() {
        buf.push_str("_No errors detected._\n\n");
    } else {
        for e in errors {
            let msg = truncate_with_marker(&e.message, MAX_ERROR_MESSAGE_LENGTH);
            let annotation = line_annotations(
                issue_index,
                recurrence_costs,
                &signal_title(&Signal::Error(e.clone())),
            );
            buf.push_str(&format!(
                "- {}`{}` / `{}`: {}{}\n",
                dims_prefix(&e.persona, &e.channel, &e.seat, &e.agent, &e.machine),
                e.session_id,
                e.tool_name,
                msg,
                annotation
            ));
        }
        buf.push('\n');
    }

    // Workarounds
    buf.push_str("## Workarounds\n\n");
    if workarounds.is_empty() {
        buf.push_str("_No workarounds detected._\n\n");
    } else {
        for w in workarounds {
            let annotation = line_annotations(
                issue_index,
                recurrence_costs,
                &signal_title(&Signal::Workaround(w.clone())),
            );
            buf.push_str(&format!(
                "- {}`{}` pattern=`{}`: {}{}\n",
                dims_prefix(&w.persona, &w.channel, &w.seat, &w.agent, &w.machine),
                w.session_id,
                w.pattern,
                python_repr(&w.context),
                annotation
            ));
        }
        buf.push('\n');
    }

    // Deferrals
    buf.push_str("## Deferrals\n\n");
    if deferrals.is_empty() {
        buf.push_str("_No deferrals detected._\n\n");
    } else {
        for d in deferrals {
            buf.push_str(&format!(
                "- {}`{}` pattern=`{}`\n",
                dims_prefix(&d.persona, &d.channel, &d.seat, &d.agent, &d.machine),
                d.session_id,
                d.item
            ));
        }
        buf.push('\n');
    }

    // Patterns (session-health; see crate::health)
    buf.push_str("## Patterns\n\n");
    if patterns.is_empty() {
        buf.push_str("_No patterns detected._\n\n");
    } else {
        for p in patterns {
            let annotation = line_annotations(
                issue_index,
                recurrence_costs,
                &signal_title(&Signal::Pattern(p.clone())),
            );
            buf.push_str(&format!(
                "- {}`{}` kind=`{}`: {}{}\n",
                dims_prefix(&p.persona, &p.channel, &p.seat, &p.agent, &p.machine),
                p.session_id,
                p.pattern_kind,
                p.evidence,
                annotation
            ));
        }
        buf.push('\n');
    }

    // Personas — rendered only when fleet sessions (persona-carrying
    // handles) were scanned. Coding-only digests are unchanged.
    if !personas.is_empty() {
        // The rollup counts every signal detected in the persona's
        // sessions, seen or new (jilog#1xmf); say so when that differs from
        // the lists above.
        buf.push_str(if detected.is_some() { "## Personas (detected)\n\n" } else { "## Personas\n\n" });
        for (key, counts) in personas {
            // Usage suffix (jilog#2hwm): tokens whenever the sessions carried
            // usage data, dollars only when transcripts carried cost — jilog
            // holds no price tables, so cell sessions stay tokens-only.
            let usage = if counts.has_usage() {
                match &counts.cost_usd {
                    Some(c) => format!(
                        " — {} in / {} out tokens, {}",
                        counts.input_tokens, counts.output_tokens, format_usd(c)
                    ),
                    None => format!(
                        " — {} in / {} out tokens",
                        counts.input_tokens, counts.output_tokens
                    ),
                }
            } else {
                String::new()
            };
            if counts.signal_total() == 0 {
                buf.push_str(&format!(
                    "- `{}`: no signals ({} session(s)){}\n",
                    key, counts.sessions, usage
                ));
            } else {
                buf.push_str(&format!(
                    "- `{}`: {} corrections, {} errors, {} workarounds, {} deferrals, {} patterns ({} session(s)){}\n",
                    key,
                    counts.corrections,
                    counts.errors,
                    counts.workarounds,
                    counts.deferrals,
                    counts.patterns,
                    counts.sessions,
                    usage
                ));
            }
        }
        buf.push('\n');
    }

    // Spend — rendered when at least one session reported stats OR the
    // archive block is available. No empty section otherwise: message-only
    // readers without agentsview stay silent here, byte-identical to before.
    if spend.is_some() || archive_spend.is_some() {
        buf.push_str("## Spend\n\n");
    }
    if let Some(sp) = spend {
        match &sp.total_cost_usd {
            Some(total) => buf.push_str(&format!(
                "- **Total**: {} across {} of {} session(s) with usage data\n",
                format_usd(total),
                sp.sessions_with_cost,
                sp.sessions_with_stats
            )),
            None => buf.push_str(&format!(
                "- **Total**: no cost data ({} session(s) with usage; unpriced models)\n",
                sp.sessions_with_stats
            )),
        }
        buf.push_str(&format!(
            "- **Tokens**: {} in / {} out\n",
            sp.input_tokens, sp.output_tokens
        ));
        buf.push('\n');
        if !sp.role_costs.is_empty() {
            buf.push_str("### Spend by role\n\n");
            for (role, cost) in &sp.role_costs {
                buf.push_str(&format!("- `{}`: {}\n", role, format_usd(cost)));
            }
            buf.push('\n');
        }
        if !sp.model_costs.is_empty() {
            buf.push_str("### Spend by model\n\n");
            for (model, cost) in &sp.model_costs {
                buf.push_str(&format!("- `{}`: {}\n", model, format_usd(cost)));
            }
            buf.push('\n');
        }
    }
    if let Some(a) = archive_spend {
        render_archive_spend(&mut buf, a);
    }

    buf
}

/// Fewest signals a run must detect before [`degenerate_classifier_alert`]
/// reads its share of workarounds: a quiet day with three signals, all
/// workarounds, says nothing about the detectors.
const DEGENERATE_MIN_SIGNALS: usize = 20;

/// The P0 alert message for a run whose detectors put more than nine in
/// ten signals in the workaround bucket, or None. Six digests of 2026-W47 read
/// 88/88, 78/78, 255/258 and so on: a host running a jilog build from
/// before the code-review and memory-file skips, which also counted no
/// errors (jibot-code#chk5). Real work does not produce that mix, so the
/// message says to check the build before reading the signals. The digest
/// line begins with "- **P0 ALERT**", so a refreshed digest keeps it as a
/// tool line.
pub fn degenerate_classifier_alert(counts: &KindCounts) -> Option<String> {
    let total = counts.total();
    if total < DEGENERATE_MIN_SIGNALS || counts.workarounds * 10 <= total * 9 {
        return None;
    }
    Some(format!(
        "classifier degenerate: {} of {} signals are workarounds; \
         check that this host's jilog build is current before reading them",
        counts.workarounds, total
    ))
}

/// P0 candidate lines for the workaround registers (jibot-code#x9k9): one
/// per row past expiry, then one per register that could not be read or
/// parsed. Register text is free-form, so it is made single-line first.
fn render_workaround_alerts(buf: &mut String, w: &crate::workaround_register::WorkaroundCheck) {
    for e in &w.expired {
        buf.push_str(&format!(
            "- **P0 CANDIDATE**: workaround `{}` expired {} (owner {}): {}\n",
            sanitize_display(&e.row.tracking),
            e.row.expires,
            sanitize_display(&e.row.owner),
            sanitize_display(&e.row.workaround),
        ));
    }
    for p in &w.problems {
        buf.push_str(&format!(
            "- **P0 CANDIDATE**: workaround register `{}` was not checked: {}\n",
            sanitize_display(&crate::util::contract_tilde(&p.register)),
            sanitize_display(&p.message),
        ));
    }
}

const WORKAROUND_FRONTMATTER: [&str; 3] = [
    "workarounds_standing: ",
    "workarounds_expired: ",
    "workaround_register_problems: ",
];
const WORKAROUND_CANDIDATE: &str = "- **P0 CANDIDATE**: workaround ";
const NO_P0: &str = "_No P0 alerts._";

/// Replace the workaround-register lines of an already-written digest with
/// `w`'s, keeping every other line: the frontmatter counts, the P0
/// CANDIDATE lines (tool alerts stay first) and `p0_count`, which keeps the
/// tool alerts it had. A digest without a frontmatter or a P0 Alerts
/// section is returned unchanged.
fn refresh_workaround_block(existing: &str, w: &crate::workaround_register::WorkaroundCheck) -> String {
    let Some(rest) = existing.strip_prefix("---\n") else {
        return existing.to_string();
    };
    let Some(fm_end) = rest.find("\n---\n") else {
        return existing.to_string();
    };
    let (front, body) = (&rest[..fm_end + 1], &rest[fm_end + 1..]);
    let Some(p0_start) = body.find("## P0 Alerts\n") else {
        return existing.to_string();
    };
    let section_start = p0_start + "## P0 Alerts\n".len();
    let section_end = body[section_start..]
        .find("\n## ")
        .map(|i| section_start + i + 1)
        .unwrap_or(body.len());
    let section = &body[section_start..section_end];
    let tool_lines: Vec<&str> = section
        .lines()
        .filter(|l| l.starts_with("- ") && !l.starts_with(WORKAROUND_CANDIDATE))
        .collect();

    let mut new_front = String::new();
    for line in front.lines() {
        if WORKAROUND_FRONTMATTER.iter().any(|k| line.starts_with(k)) {
            continue;
        }
        if line.starts_with("p0_count: ") {
            new_front.push_str(&format!("p0_count: {}\n", tool_lines.len() + w.alert_count()));
        } else {
            new_front.push_str(line);
            new_front.push('\n');
        }
    }
    new_front.push_str(&format!("{}{}\n", WORKAROUND_FRONTMATTER[0], w.standing));
    new_front.push_str(&format!("{}{}\n", WORKAROUND_FRONTMATTER[1], w.expired.len()));
    new_front.push_str(&format!("{}{}\n", WORKAROUND_FRONTMATTER[2], w.problems.len()));

    let mut new_section = String::from("\n");
    if tool_lines.is_empty() && w.alert_count() == 0 {
        new_section.push_str(NO_P0);
        new_section.push_str("\n\n");
    } else {
        for l in &tool_lines {
            new_section.push_str(l);
            new_section.push('\n');
        }
        render_workaround_alerts(&mut new_section, w);
        new_section.push('\n');
    }

    format!(
        "---\n{}{}{}{}",
        new_front,
        &body[..section_start],
        new_section,
        &body[section_end..]
    )
}

/// The "Archive spend (agentsview)" block: yesterday, trailing 7d, top
/// models (jilog#heyg). Agents by cost descending; the five most expensive
/// models. The trailing line names the zone the days are bucketed in
/// (jilog#0qpq) so a reader can tell it from a report on another clock.
fn render_archive_spend(buf: &mut String, a: &crate::archive_spend::ArchiveSpend) {
    /// ` — codex $1.00, claude $2.00`, or nothing when the period has no
    /// per-agent rows.
    fn agents(p: &crate::archive_spend::PeriodSpend) -> String {
        let list = p
            .agents_by_cost()
            .iter()
            .map(|(agent, cost)| format!("{} {}", sanitize_display(agent), format_usd(cost)))
            .collect::<Vec<_>>()
            .join(", ");
        if list.is_empty() {
            String::new()
        } else {
            format!(" — {}", list)
        }
    }
    buf.push_str("### Archive spend (agentsview)\n\n");
    match &a.yesterday {
        Some(y) => buf.push_str(&format!(
            "- **Yesterday ({})**: {}{}\n",
            a.week_to,
            format_usd(&y.total_usd),
            agents(y)
        )),
        None => buf.push_str(&format!("- **Yesterday ({})**: no archive rows\n", a.week_to)),
    }
    buf.push_str(&format!(
        "- **Trailing 7d ({} – {}, days in {})**: {} across {} day(s){}\n",
        a.week_from,
        a.week_to,
        sanitize_display(&a.timezone),
        format_usd(&a.week.total_usd),
        a.week.days,
        agents(&a.week)
    ));
    let models = a
        .week
        .top_models(5)
        .iter()
        .map(|(m, c)| format!("`{}` {}", sanitize_display(m), format_usd(c)))
        .collect::<Vec<_>>()
        .join(", ");
    if !models.is_empty() {
        buf.push_str(&format!("- **Top models (7d)**: {}\n", models));
    }
    buf.push('\n');
}

// ---------------------------------------------------------------------------
// write_digest — convenience wrapper (creates dir + writes file)
// ---------------------------------------------------------------------------

/// Write a digest file to `<digest_dir>/learning-digest-<date>.md`.
///
/// `issue_index` is forwarded to `render_digest` for bidirectional linking
/// annotations. Pass `&HashMap::new()` when no tracker is active.
#[allow(clippy::too_many_arguments)]
pub fn write_digest(
    date: &str,
    corrections: &[Correction],
    errors: &[ErrorSignal],
    workarounds: &[Workaround],
    deferrals: &[DeferralSignal],
    patterns: &[PatternSignal],
    p0_alerts: &HashMap<String, BTreeSet<String>>,
    spend: Option<&SpendSummary>,
    archive_spend: Option<&crate::archive_spend::ArchiveSpend>,
    recurrence_costs: &HashMap<String, String>,
    digest_dir: &Path,
    issue_index: &HashMap<String, IssueRef>,
    personas: &BTreeMap<String, PersonaCounts>,
    ledger_counts: Option<&LedgerCounts>,
    workaround_check: Option<&crate::workaround_register::WorkaroundCheck>,
    build_commit: Option<&str>,
) -> Result<PathBuf, JilogReviewError> {
    std::fs::create_dir_all(digest_dir)?;
    let path = crate::util::digest_file_path(digest_dir, date);
    let mut body = render_digest_full(
        date, corrections, errors, workarounds, deferrals, patterns, p0_alerts,
        spend, archive_spend, recurrence_costs, issue_index, personas, ledger_counts,
        workaround_check,
    );
    if let Some(commit) = build_commit {
        body = stamp_build_commit(&body, commit);
    }
    // Atomic (jilog#1xmf): a failed write must never leave a truncated
    // digest, which a later same-date run would preserve.
    crate::reader::write_atomic(&path, &body)?;
    Ok(path)
}

/// Insert `jilog_commit: <commit>` after the frontmatter's `date:` line
/// (jibot-code#gtqd). macazbd wrote a week of digests with a build that
/// predated a merged fix, and the weekly synthesis filed the fixed defect
/// again; with the commit second in the frontmatter, a stale build shows in
/// every digest the synthesis reads, ahead of any truncation. A body whose
/// frontmatter does not open with a `date:` line is returned unchanged. A
/// preserved same-date digest keeps the commit of the run that wrote it.
pub fn stamp_build_commit(body: &str, commit: &str) -> String {
    let commit: String = commit.chars().filter(|c| !c.is_control()).collect();
    let Some(rest) = body.strip_prefix("---\n") else {
        return body.to_string();
    };
    if !rest.starts_with("date: ") || !rest.contains("\n---\n") {
        return body.to_string();
    }
    let Some(line_end) = rest.find('\n') else {
        return body.to_string();
    };
    let at = "---\n".len() + line_end + 1;
    format!("{}jilog_commit: {}\n{}", &body[..at], commit, &body[at..])
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Fleet-dimension bullet prefix: `` `persona@channel` `` (with trailing
/// space) when the signal carries a persona, empty otherwise — so
/// coding-session lines stay byte-identical to the pre-dims format.
fn dims_prefix(
    persona: &Option<String>,
    channel: &Option<String>,
    seat: &Option<String>,
    agent: &Option<String>,
    machine: &Option<String>,
) -> String {
    let mut prefix = match persona_key(persona, channel) {
        Some(key) => format!("`{}` ", key),
        None => String::new(),
    };
    if let Some(seat) = seat {
        prefix.push_str(&format!("`seat:{}` ", sanitize_display(seat)));
    }
    if let Some(agent) = agent {
        prefix.push_str(&format!("`agent:{}` ", sanitize_display(agent)));
    }
    if let Some(machine) = machine {
        prefix.push_str(&format!("`machine:{}` ", sanitize_display(machine)));
    }
    prefix
}

/// Build the `(→ backend#N)` annotation suffix for a digest bullet line.
///
/// Returns an empty string if `signal_key` is not in `issue_index` (so the
/// bullet is byte-identical to the pre-annotation format for that line).
fn issue_annotation(issue_index: &HashMap<String, IssueRef>, signal_key: &str) -> String {
    match issue_index.get(signal_key) {
        Some(issue) => {
            // IssueRef.id is "#N" for kata; strip the leading '#' to avoid "kata##N".
            let id_num = issue.id.trim_start_matches('#');
            format!(" (→ {}#{})", issue.backend, id_num)
        }
        None => String::new(),
    }
}

/// All annotation suffixes for a digest bullet line: the issue link (if the
/// signal was filed) plus the week-over-week cost annotation (if the signal
/// recurred and its sessions carried cost data). Empty when neither applies,
/// keeping unaffected lines byte-identical.
fn line_annotations(
    issue_index: &HashMap<String, IssueRef>,
    recurrence_costs: &HashMap<String, String>,
    signal_key: &str,
) -> String {
    let mut out = issue_annotation(issue_index, signal_key);
    if let Some(total) = recurrence_costs.get(signal_key) {
        out.push_str(&format!(" (recurred in sessions totaling {})", total));
    }
    out
}

/// Format a Decimal as dollars: at least two decimal places ($4.20, not
/// $4.2), but sub-cent precision is preserved, never rounded away ($0.0003).
fn format_usd(d: &Decimal) -> String {
    let mut d = *d;
    if d.scale() < 2 {
        d.rescale(2);
    }
    format!("${}", d)
}

/// Fold one session's stats into the spend totals, the per-session cost
/// map, and the persona usage rollup (jilog#2hwm). Shared by the normal
/// scan path and the stats-only (no messages/events) path.
/// `count_session`: true on the stats-only path, where the signal-stamping
/// block (which normally counts the session into the persona rollup) never
/// runs.
/// Where a processed session stands against the `.scanned` sidecar.
#[derive(Debug, PartialEq, Eq)]
enum ScanState {
    /// Its transcript has not changed since its last scan: skip it.
    Unchanged,
    /// Its transcript changed after its last scan: scan it again; the
    /// signal ledger keeps what was already counted out of the digest.
    Grown,
    /// No watermark under its id: it was processed before watermarks
    /// existed. It is baselined: read once, its signals recorded as already
    /// counted. Watermarks never expire, so a session resumed after months
    /// is rescanned, not baselined.
    NoWatermark,
}

/// Compare a processed session's transcript modified time with the one
/// recorded under its own session id at its last scan (jibot-code#w3x1).
fn scan_state(scanned: &RetrySessions, session_id: &str, modified: DateTime<Utc>) -> ScanState {
    match scanned.entries().get(session_id) {
        Some(last) if modified > *last => ScanState::Grown,
        Some(_) => ScanState::Unchanged,
        None => ScanState::NoWatermark,
    }
}

/// The `.scanned` sidecar after a run: the earlier watermarks, each
/// session scanned this run (baselines included) moved to its transcript's
/// modified time, keyed by the reader's own session id. Nothing expires: the processed file never forgets a session either, and
/// a processed session without a watermark would be baselined, silently
/// absorbing whatever it was resumed with.
fn next_scan_watermarks(
    before: &HashMap<String, DateTime<Utc>>,
    scanned_modified: &HashMap<String, DateTime<Utc>>,
) -> HashMap<String, DateTime<Utc>> {
    let mut entries = before.clone();
    entries.extend(scanned_modified.iter().map(|(sid, m)| (sid.clone(), *m)));
    entries
}

fn fold_session_stats(
    spend: &mut SpendSummary,
    session_costs: &mut HashMap<String, Decimal>,
    personas: &mut BTreeMap<(String, Option<String>), PersonaCounts>,
    handle: &TranscriptHandle,
    stats: &crate::reader::SessionStats,
    count_session: bool,
) {
    let cost = accumulate_stats(spend, stats, &handle.session_id);
    if let Some(c) = cost {
        session_costs.insert(handle.session_id.clone(), c);
    }
    // Tokens always; cost only when the transcript carried one.
    if let Some(persona) = handle.persona.clone() {
        let counts = personas
            .entry((persona.clone(), handle.channel.clone()))
            .or_insert_with(|| PersonaCounts {
                persona,
                channel: handle.channel.clone(),
                ..Default::default()
            });
        if count_session {
            counts.sessions += 1;
        }
        counts.input_tokens += stats.input_tokens;
        counts.output_tokens += stats.output_tokens;
        if let Some(c) = cost {
            counts.cost_usd = Some(counts.cost_usd.unwrap_or(Decimal::ZERO) + c);
        }
    }
}

/// Fold one session's [`SessionStats`] into the run-wide [`SpendSummary`].
/// Returns the session's parsed cost when it had one (for the recurrence
/// annotation's session-cost map).
fn accumulate_stats(
    spend: &mut SpendSummary,
    stats: &crate::reader::SessionStats,
    session_id: &str,
) -> Option<Decimal> {
    spend.sessions_with_stats += 1;
    spend.input_tokens += stats.input_tokens;
    spend.output_tokens += stats.output_tokens;

    for (model, cost_str) in &stats.model_costs {
        match Decimal::from_str(cost_str) {
            Ok(c) => *spend.model_costs.entry(model.clone()).or_insert(Decimal::ZERO) += c,
            Err(e) => tracing::warn!(
                "session {}: unparseable model cost '{}': {}",
                session_id, cost_str, e
            ),
        }
    }

    let cost_str = stats.cost_usd.as_deref()?;
    let cost = match Decimal::from_str(cost_str) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("session {}: unparseable cost_usd '{}': {}", session_id, cost_str, e);
            return None;
        }
    };
    spend.sessions_with_cost += 1;
    spend.total_cost_usd = Some(spend.total_cost_usd.unwrap_or(Decimal::ZERO) + cost);
    let role_key = stats.role.clone().unwrap_or_else(|| "(root)".to_string());
    *spend.role_costs.entry(role_key).or_insert(Decimal::ZERO) += cost;
    Some(cost)
}

/// Build the week-over-week cost annotations: signal_title → formatted sum
/// of the costs of the distinct sessions in which that (recurring) signal
/// occurred during this run. Titles not in `pre_open_titles` are not
/// recurrences; sessions without known cost contribute nothing, and a title
/// whose sessions carried no cost at all gets no annotation.
fn recurrence_cost_annotations(
    signals: impl Iterator<Item = Signal>,
    pre_open_titles: &HashSet<String>,
    session_costs: &HashMap<String, Decimal>,
) -> HashMap<String, String> {
    if pre_open_titles.is_empty() {
        return HashMap::new();
    }
    let mut title_sessions: HashMap<String, BTreeSet<String>> = HashMap::new();
    for signal in signals {
        let title = signal_title(&signal);
        if pre_open_titles.contains(&title) {
            title_sessions
                .entry(title)
                .or_default()
                .insert(signal.session_id().to_string());
        }
    }
    let mut out = HashMap::new();
    for (title, sessions) in title_sessions {
        let mut sum = Decimal::ZERO;
        let mut any = false;
        for sess in &sessions {
            if let Some(cost) = session_costs.get(sess) {
                sum += *cost;
                any = true;
            }
        }
        if any {
            out.insert(title, format_usd(&sum));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Tests — ported from opsctl/crates/opsctl/src/review_nightly.rs
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("jilog-test-digest")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    // Helper: empty issue index (no tracker active).
    fn no_issues() -> HashMap<String, IssueRef> {
        HashMap::new()
    }

    #[test]
    fn digest_frontmatter_has_counts() {
        let corrections = vec![Correction { session_id: "a".into(), context: "fix it".into(), ..Default::default() }];
        let body = render_digest("2026-04-30", &corrections, &[], &[], &[], &[], &HashMap::new(), None, None, &HashMap::new(), &no_issues(), &BTreeMap::new());
        assert!(body.starts_with("---\n"));
        assert!(body.contains("date: 2026-04-30"));
        assert!(body.contains("signals_captured: 1"));
        assert!(body.contains("corrections: 1"));
        assert!(body.contains("errors: 0"));
        assert!(body.contains("deferrals: 0"));
    }

    fn expired_check() -> crate::workaround_register::WorkaroundCheck {
        use crate::workaround_register::*;
        WorkaroundCheck {
            registers: 2,
            standing: 3,
            expired: vec![ExpiredWorkaround {
                register: PathBuf::from("/r/one.md"),
                row: StandingRow {
                    workaround: "Codex `reviews` run\non joimba".into(),
                    hosts: "macct".into(),
                    tracking: "jibot-code#3x7y".into(),
                    upstream: Some("codex-cli 0.154.0".into()),
                    owner: "macct host".into(),
                    added: NaiveDate::from_ymd_opt(2026, 10, 1).unwrap(),
                    reviewed: Some(NaiveDate::from_ymd_opt(2026, 10, 1).unwrap()),
                    expires: NaiveDate::from_ymd_opt(2026, 10, 31).unwrap(),
                },
            }],
            problems: vec![RegisterProblem {
                register: PathBuf::from("/r/two.md"),
                message: "no '## Standing' section".into(),
            }],
        }
    }

    #[test]
    fn degenerate_classifier_alert_reads_the_workaround_share() {
        // jibot-code#chk5: more than nine in ten signals, at least 20 of them.
        let counts = |workarounds, errors| KindCounts { workarounds, errors, ..Default::default() };
        for (w, e, fires) in [
            (88, 0, true),
            (255, 3, true),
            (19, 1, true),
            (18, 2, false), // exactly nine in ten
            (19, 0, false), // too few signals
            (101, 596, false),
            (0, 0, false),
        ] {
            assert_eq!(degenerate_classifier_alert(&counts(w, e)).is_some(), fires, "{w}/{e}");
        }
        assert_eq!(
            degenerate_classifier_alert(&counts(255, 3)).unwrap(),
            "classifier degenerate: 255 of 258 signals are workarounds; \
             check that this host's jilog build is current before reading them"
        );
    }

    #[test]
    fn digest_raises_and_keeps_the_degenerate_classifier_alert() {
        let workarounds: Vec<Workaround> = (0..20)
            .map(|i| Workaround {
                session_id: format!("s{i}"),
                pattern: "TODO".into(),
                context: "I'll fetch the Mastodon status".into(),
                ..Default::default()
            })
            .collect();
        let body = render_digest_full(
            "2026-11-20", &[], &[], &workarounds, &[], &[], &HashMap::new(), None, None,
            &HashMap::new(), &no_issues(), &BTreeMap::new(), None, None,
        );
        assert!(body.contains("p0_count: 1\n"), "{body}");
        assert!(!body.contains("_No P0 alerts._"), "{body}");
        assert!(body.contains("**P0 ALERT**: classifier degenerate: 20 of 20 signals"), "{body}");

        // A register refresh keeps the line and counts it.
        let refreshed = refresh_workaround_block(&body, &expired_check());
        assert!(refreshed.contains("p0_count: 3\n"), "{refreshed}");
        assert!(refreshed.contains("**P0 ALERT**: classifier degenerate"), "{refreshed}");

        // Nineteen workarounds: no alert.
        let body = render_digest_full(
            "2026-11-20", &[], &[], &workarounds[..19], &[], &[], &HashMap::new(), None, None,
            &HashMap::new(), &no_issues(), &BTreeMap::new(), None, None,
        );
        assert!(body.contains("p0_count: 0\n") && body.contains("_No P0 alerts._"), "{body}");
    }

    #[test]
    fn digest_lists_expired_workarounds_as_p0_candidates() {
        // jibot-code#x9k9: rows past expiry and unreadable registers are
        // P0 lines and count in p0_count, beside the tool alerts.
        let mut p0 = HashMap::new();
        p0.insert("bash".to_string(), BTreeSet::from(["s1".to_string(), "s2".to_string()]));
        let check = expired_check();
        let body = render_digest_full(
            "2026-11-01", &[], &[], &[], &[], &[], &p0, None, None, &HashMap::new(),
            &no_issues(), &BTreeMap::new(), None, Some(&check),
        );
        assert!(body.contains("p0_count: 3\n"), "{body}");
        assert!(body.contains("workarounds_standing: 3\nworkarounds_expired: 1\nworkaround_register_problems: 1\n---"), "{body}");
        assert!(body.contains(
            "- **P0 CANDIDATE**: workaround `jibot-code#3x7y` expired 2026-10-31 (owner macct host): Codex 'reviews' run on joimba\n"
        ), "{body}");
        assert!(body.contains(
            "- **P0 CANDIDATE**: workaround register `/r/two.md` was not checked: no '## Standing' section\n"
        ), "{body}");
        let p0_section = body.split("## Corrections").next().unwrap();
        assert!(p0_section.find("P0 ALERT").unwrap() < p0_section.find("P0 CANDIDATE").unwrap());

        // Only workaround lines: no placeholder.
        let body = render_digest_full(
            "2026-11-01", &[], &[], &[], &[], &[], &HashMap::new(), None, None, &HashMap::new(),
            &no_issues(), &BTreeMap::new(), None, Some(&check),
        );
        assert!(!body.contains("_No P0 alerts._"));

        // A clean check keeps the placeholder and adds only the counts.
        let clean = crate::workaround_register::WorkaroundCheck { registers: 1, standing: 2, ..Default::default() };
        let body = render_digest_full(
            "2026-11-01", &[], &[], &[], &[], &[], &HashMap::new(), None, None, &HashMap::new(),
            &no_issues(), &BTreeMap::new(), None, Some(&clean),
        );
        assert!(body.contains("p0_count: 0\n") && body.contains("_No P0 alerts._"));
        assert!(body.contains("workarounds_expired: 0\n"));

        // Unconfigured: byte-identical to render_digest.
        let plain = render_digest("2026-11-01", &[], &[], &[], &[], &[], &p0, None, None, &HashMap::new(), &no_issues(), &BTreeMap::new());
        assert!(!plain.contains("workarounds_standing"));
    }

    #[test]
    fn run_review_renders_and_echoes_the_workaround_check() {
        let dir = test_dir("workaround-check");
        let check = expired_check();
        let args = ReviewArgs {
            since: Utc::now() - chrono::Duration::days(1),
            digest_dir: dir.clone(),
            processed_file: None,
            date: NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(),
            dry_run: false,
            create_issues: false,
            archive_spend: None,
            workaround_check: Some(check.clone()),
            build_commit: None,
        };
        let report = run_review(&[], &crate::trackers::none::NoneTracker, &args).unwrap();
        assert_eq!(report.workaround_check, Some(check));
        let body = fs::read_to_string(&report.digest_path).unwrap();
        assert!(body.contains("P0 CANDIDATE**: workaround `jibot-code#3x7y`"), "{body}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_matches_a_fresh_render() {
        // Refreshing a digest rendered with one check (or none) must give
        // the bytes a fresh render with the new check gives.
        use crate::workaround_register::WorkaroundCheck;
        let mut tools = HashMap::new();
        tools.insert("bash".to_string(), BTreeSet::from(["s1".to_string()]));
        let corrections = vec![Correction { session_id: "a".into(), context: "fix it".into(), ..Default::default() }];
        let clean = WorkaroundCheck { registers: 1, standing: 4, ..Default::default() };
        let render = |p0: &HashMap<String, BTreeSet<String>>, w: Option<&WorkaroundCheck>| {
            render_digest_full(
                "2026-11-01", &corrections, &[], &[], &[], &[], p0, None, None, &HashMap::new(),
                &no_issues(), &BTreeMap::new(), None, w,
            )
        };
        let empty = HashMap::new();
        for p0 in [&empty, &tools] {
            for before in [None, Some(&clean), Some(&expired_check())] {
                for after in [&clean, &expired_check()] {
                    let old = render(p0, before);
                    assert_eq!(refresh_workaround_block(&old, after), render(p0, Some(after)), "{old}");
                }
            }
        }
        assert_eq!(refresh_workaround_block("no frontmatter", &clean), "no frontmatter");
    }

    #[test]
    fn preserved_digest_gets_the_new_register_check() {
        // A same-date rerun with nothing new keeps the digest's findings but
        // must show this run's register check (jibot-code#x9k9 review).
        let dir = test_dir("workaround-preserve");
        let date = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let path = crate::util::digest_file_path(&dir, "2026-11-01");
        let mut tools = HashMap::new();
        tools.insert("bash".to_string(), BTreeSet::from(["s1".to_string()]));
        let earlier = render_digest_full(
            "2026-11-01", &[], &[], &[], &[], &[], &tools, None, None, &HashMap::new(),
            &no_issues(), &BTreeMap::new(), None, None,
        );
        fs::write(&path, &earlier).unwrap();
        let check = expired_check();
        let args = ReviewArgs {
            since: Utc::now() - chrono::Duration::days(1),
            digest_dir: dir.clone(),
            processed_file: None,
            date,
            dry_run: false,
            create_issues: false,
            archive_spend: None,
            workaround_check: Some(check.clone()),
            build_commit: None,
        };
        let report = run_review(&[], &crate::trackers::none::NoneTracker, &args).unwrap();
        assert_eq!(report.sessions_scanned, 0);
        assert_eq!(report.workaround_check, Some(check));
        let body = fs::read_to_string(&path).unwrap();
        assert!(body.contains("p0_count: 3\n"), "{body}");
        assert!(body.contains("**P0 ALERT**: `bash`"), "tool alert kept: {body}");
        assert!(body.contains("P0 CANDIDATE**: workaround `jibot-code#3x7y`"), "{body}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn digest_empty_sections_use_placeholder() {
        let body = render_digest("2026-04-30", &[], &[], &[], &[], &[], &HashMap::new(), None, None, &HashMap::new(), &no_issues(), &BTreeMap::new());
        assert!(body.contains("_No P0 alerts._"));
        assert!(body.contains("_No corrections detected._"));
        assert!(body.contains("_No errors detected._"));
        assert!(body.contains("_No workarounds detected._"));
        assert!(body.contains("_No deferrals detected._"));
        assert!(body.contains("_No patterns detected._"));
    }

    #[test]
    fn digest_p0_includes_session_list() {
        let mut p0 = HashMap::new();
        let mut sessions = BTreeSet::new();
        sessions.insert("aaa".into());
        sessions.insert("bbb".into());
        sessions.insert("ccc".into());
        p0.insert("bash".into(), sessions);
        let body = render_digest("2026-04-30", &[], &[], &[], &[], &[], &p0, None, None, &HashMap::new(), &no_issues(), &BTreeMap::new());
        assert!(body.contains("`bash` failed in 3 distinct sessions"));
        assert!(body.contains("aaa, bbb, ccc"));
    }

    #[test]
    fn digest_corrections_use_python_repr() {
        let corrections = vec![Correction {
            session_id: "abc".into(),
            context: "don't do that".into(),
            ..Default::default()
        }];
        let body = render_digest("2026-04-30", &corrections, &[], &[], &[], &[], &HashMap::new(), None, None, &HashMap::new(), &no_issues(), &BTreeMap::new());
        // Single quote inside should be escaped: \'
        assert!(body.contains("'don\\'t do that'"), "digest body: {}", body);
    }

    #[test]
    fn digest_errors_truncated_with_marker() {
        let errors = vec![ErrorSignal {
            session_id: "s1".into(),
            tool_name: "bash".into(),
            message: "x".repeat(600),
            ..Default::default()
        }];
        let body = render_digest("2026-04-30", &[], &errors, &[], &[], &[], &HashMap::new(), None, None, &HashMap::new(), &no_issues(), &BTreeMap::new());
        assert!(body.contains("[truncated]"));
    }

    #[test]
    fn digest_patterns_render_kind_and_evidence() {
        let patterns = vec![PatternSignal {
            session_id: "s1".into(),
            description: "compaction storm: 4 compactions within 10 minutes".into(),
            pattern_kind: "compaction_storm".into(),
            evidence: "4 compactions 09:01-09:08".into(),
            ..Default::default()
        }];
        let body = render_digest("2026-07-05", &[], &[], &[], &[], &patterns, &HashMap::new(), None, None, &HashMap::new(), &no_issues(), &BTreeMap::new());
        assert!(body.contains("signals_captured: 1"));
        assert!(body.contains("patterns: 1"));
        assert!(body.contains("## Patterns"));
        assert!(body.contains("- `s1` kind=`compaction_storm`: 4 compactions 09:01-09:08"));
    }

    #[test]
    fn digest_patterns_annotated_when_issue_filed() {
        let pattern = PatternSignal {
            session_id: "s1".into(),
            description: "stuck loop: `bash` called 5 times with identical arguments".into(),
            pattern_kind: "stuck_loop".into(),
            evidence: "`bash` x5 identical arguments 09:00-09:04".into(),
            ..Default::default()
        };
        let signal = Signal::Pattern(pattern.clone());
        let issue_ref = IssueRef {
            id: "#9".to_string(),
            backend: "kata".to_string(),
            url: None,
            title: signal_title(&signal),
        };
        let mut index = HashMap::new();
        index.insert(signal_title(&signal), issue_ref);

        let body = render_digest("2026-07-05", &[], &[], &[], &[], &[pattern], &HashMap::new(), None, None, &HashMap::new(), &index, &BTreeMap::new());
        assert!(body.contains("(→ kata#9)"), "annotation missing in:\n{}", body);
    }

    #[test]
    fn digest_deferrals_render_item() {
        let deferrals = vec![DeferralSignal {
            session_id: "s1".into(),
            item: "next session".into(),
            ..Default::default()
        }];
        let body = render_digest("2026-04-30", &[], &[], &[], &deferrals, &[], &HashMap::new(), None, None, &HashMap::new(), &no_issues(), &BTreeMap::new());
        assert!(body.contains("signals_captured: 1"));
        assert!(body.contains("- `s1` pattern=`next session`"));
    }

    #[test]
    fn write_digest_creates_file() {
        let dir = test_dir("digest-write");
        let path = write_digest("2026-04-30", &[], &[], &[], &[], &[], &HashMap::new(), None, None, &HashMap::new(), &dir, &no_issues(), &BTreeMap::new(), None, None, None).unwrap();
        assert!(path.exists());
        assert_eq!(path.file_name().unwrap(), "learning-digest-2026-04-30.md");
        let body = fs::read_to_string(&path).unwrap();
        assert!(!body.contains("jilog_commit:"), "no commit given, no line:\n{body}");
        let _ = fs::remove_dir_all(&dir);
    }

    // jibot-code#gtqd: the digest names the jilog build that wrote it.
    #[test]
    fn stamp_build_commit_goes_second_in_the_frontmatter() {
        let body = render_digest("2026-11-22", &[], &[], &[], &[], &[], &HashMap::new(), None, None, &HashMap::new(), &no_issues(), &BTreeMap::new());
        let sha = "de612ec188630ab353497e9a66dd0217742503d1";
        let stamped = stamp_build_commit(&body, sha);
        assert!(
            stamped.starts_with(&format!("---\ndate: 2026-11-22\njilog_commit: {sha}\nsignals_captured: 0\n")),
            "{stamped}"
        );
        // Only the one line is added.
        assert_eq!(stamped.replace(&format!("jilog_commit: {sha}\n"), ""), body);
        // Control characters cannot break the frontmatter.
        assert!(stamp_build_commit(&body, "abc\n---\nx").contains("jilog_commit: abc---x\n"));
        // No frontmatter, or one not opening with date: unchanged.
        assert_eq!(stamp_build_commit("no frontmatter", sha), "no frontmatter");
        let odd = "---\nsignals_captured: 1\n---\n";
        assert_eq!(stamp_build_commit(odd, sha), odd);
        assert_eq!(stamp_build_commit("---\ndate: x\n", sha), "---\ndate: x\n");
    }

    #[test]
    fn run_review_writes_the_build_commit_and_a_preserved_digest_keeps_its_own() {
        use crate::trackers::NoneTracker;
        use chrono::{NaiveDate, Utc};

        let dir = test_dir("build-commit");
        let date = NaiveDate::from_ymd_opt(2026, 11, 22).unwrap();
        let digest_path = dir.join("learning-digest-2026-11-22.md");
        let readers: Vec<Box<dyn Reader>> = Vec::new();
        let args = |commit: &str| ReviewArgs {
            since: Utc::now() - chrono::Duration::days(1),
            digest_dir: dir.clone(),
            processed_file: None,
            date,
            dry_run: false,
            create_issues: false,
            archive_spend: None,
            workaround_check: Some(crate::workaround_register::WorkaroundCheck::default()),
            build_commit: Some(commit.to_string()),
        };
        run_review(&readers, &NoneTracker, &args("aaaa")).unwrap();
        let first = fs::read_to_string(&digest_path).unwrap();
        assert!(first.starts_with("---\ndate: 2026-11-22\njilog_commit: aaaa\n"), "{first}");

        // A same-date rerun that scans nothing preserves the digest (and
        // refreshes its register lines); the findings, and the commit that
        // wrote them, stay.
        run_review(&readers, &NoneTracker, &args("bbbb")).unwrap();
        let second = fs::read_to_string(&digest_path).unwrap();
        assert!(second.contains("jilog_commit: aaaa\n"), "{second}");
        assert!(!second.contains("bbbb"), "{second}");
        let _ = fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // Mid-day re-run preservation: a second run that finds zero new sessions
    // must NOT overwrite a digest written by an earlier run for the same
    // date.
    // -----------------------------------------------------------------------

    #[test]
    fn run_review_preserves_existing_digest_when_nothing_scanned() {
        use crate::trackers::NoneTracker;
        use chrono::{NaiveDate, Utc};

        let dir = test_dir("preserve");
        let date = NaiveDate::from_ymd_opt(2026, 5, 18).unwrap();
        let digest_path = dir.join("learning-digest-2026-05-18.md");

        // Seed: a populated digest from an earlier run.
        let seeded = "---\ndate: 2026-05-18\nsignals_captured: 99\n---\nSEEDED-FROM-EARLIER-RUN\n";
        fs::write(&digest_path, seeded).unwrap();

        // Re-run with zero readers (sessions_scanned = 0) on the same date.
        let readers: Vec<Box<dyn Reader>> = Vec::new();
        let tracker = NoneTracker;
        let args = ReviewArgs {
            since: Utc::now() - chrono::Duration::days(1),
            digest_dir: dir.clone(),
            processed_file: None,
            date,
            dry_run: false,
            create_issues: false,
            archive_spend: None,
            workaround_check: None,
            build_commit: None,
        };
        let report = run_review(&readers, &tracker, &args).unwrap();
        assert_eq!(report.sessions_scanned, 0);

        // Critical: the seeded content must still be there.
        let body = fs::read_to_string(&digest_path).unwrap();
        assert!(
            body.contains("SEEDED-FROM-EARLIER-RUN"),
            "mid-day re-run with 0 sessions overwrote the populated digest"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_review_writes_digest_when_file_absent_even_with_no_sessions() {
        use crate::trackers::NoneTracker;
        use chrono::{NaiveDate, Utc};

        let dir = test_dir("first-empty");
        let date = NaiveDate::from_ymd_opt(2026, 5, 18).unwrap();
        let digest_path = dir.join("learning-digest-2026-05-18.md");
        assert!(!digest_path.exists());

        let readers: Vec<Box<dyn Reader>> = Vec::new();
        let tracker = NoneTracker;
        let args = ReviewArgs {
            since: Utc::now() - chrono::Duration::days(1),
            digest_dir: dir.clone(),
            processed_file: None,
            date,
            dry_run: false,
            create_issues: false,
            archive_spend: None,
            workaround_check: None,
            build_commit: None,
        };
        run_review(&readers, &tracker, &args).unwrap();

        // First run of the day with nothing to scan still produces a
        // digest skeleton, so downstream tooling can grep for today's file.
        assert!(digest_path.exists(), "first run of the day should write the empty digest");
        let body = fs::read_to_string(&digest_path).unwrap();
        assert!(body.contains("signals_captured: 0"));
        let _ = fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // Spend section (W3)
    // -----------------------------------------------------------------------

    #[test]
    fn digest_spend_section_renders_totals_roles_models() {
        let spend = SpendSummary {
            total_cost_usd: Some(Decimal::from_str("4.2").unwrap()),
            sessions_with_stats: 3,
            sessions_with_cost: 2,
            input_tokens: 12345,
            output_tokens: 678,
            role_costs: BTreeMap::from([
                ("(root)".to_string(), Decimal::from_str("3.1").unwrap()),
                ("explore".to_string(), Decimal::from_str("1.1").unwrap()),
            ]),
            model_costs: BTreeMap::from([
                ("claude-opus-4-8".to_string(), Decimal::from_str("4.2").unwrap()),
            ]),
        };
        let body = render_digest(
            "2026-07-05", &[], &[], &[], &[], &[], &HashMap::new(),
            Some(&spend), None, &HashMap::new(), &no_issues(), &BTreeMap::new(),
        );
        assert!(body.contains("## Spend"));
        assert!(body.contains("- **Total**: $4.20 across 2 of 3 session(s) with usage data"));
        assert!(body.contains("- **Tokens**: 12345 in / 678 out"));
        assert!(body.contains("### Spend by role"));
        assert!(body.contains("- `(root)`: $3.10"));
        assert!(body.contains("- `explore`: $1.10"));
        assert!(body.contains("### Spend by model"));
        assert!(body.contains("- `claude-opus-4-8`: $4.20"));
    }

    #[test]
    fn digest_spend_section_absent_without_stats() {
        let body = render_digest(
            "2026-07-05", &[], &[], &[], &[], &[], &HashMap::new(),
            None, None, &HashMap::new(), &no_issues(), &BTreeMap::new(),
        );
        assert!(!body.contains("## Spend"), "no stats → no Spend section:\n{}", body);
    }

    #[test]
    fn digest_spend_all_unpriced_says_no_cost_data() {
        let spend = SpendSummary {
            total_cost_usd: None,
            sessions_with_stats: 2,
            sessions_with_cost: 0,
            input_tokens: 10,
            output_tokens: 1,
            ..Default::default()
        };
        let body = render_digest(
            "2026-07-05", &[], &[], &[], &[], &[], &HashMap::new(),
            Some(&spend), None, &HashMap::new(), &no_issues(), &BTreeMap::new(),
        );
        assert!(body.contains("- **Total**: no cost data (2 session(s) with usage; unpriced models)"));
        assert!(!body.contains("### Spend by role"), "no costs → no role table");
    }

    #[test]
    fn format_usd_pads_cents_but_keeps_subcent_precision() {
        assert_eq!(format_usd(&Decimal::from_str("4.2").unwrap()), "$4.20");
        assert_eq!(format_usd(&Decimal::from_str("7").unwrap()), "$7.00");
        assert_eq!(format_usd(&Decimal::from_str("0.0003").unwrap()), "$0.0003");
        assert_eq!(format_usd(&Decimal::from_str("4.20").unwrap()), "$4.20");
    }

    // -----------------------------------------------------------------------
    // Week-over-week recurrence cost annotation (W3)
    // -----------------------------------------------------------------------

    use crate::reader::{Message, SessionStats, TranscriptHandle};

    /// One-session reader with canned messages and stats.
    struct FixtureReader {
        session_id: String,
        messages: Vec<Message>,
        stats: Option<SessionStats>,
        persona: Option<String>,
        channel: Option<String>,
        agent: Option<String>,
        machine: Option<String>,
        dedupe_key: Option<String>,
    }

    /// One instant per test process: a fixture transcript does not change
    /// between two runs of a test, so its modified time must not either, or
    /// every processed fixture session would look grown and be rescanned
    /// (jibot-code#w3x1).
    fn fixture_modified() -> DateTime<Utc> {
        static AT: std::sync::OnceLock<DateTime<Utc>> = std::sync::OnceLock::new();
        *AT.get_or_init(Utc::now)
    }

    impl Reader for FixtureReader {
        fn name(&self) -> &str {
            "fixture"
        }
        fn agent(&self, _handle: &TranscriptHandle) -> Option<String> {
            self.agent.clone()
        }
        fn machine(&self, _handle: &TranscriptHandle) -> Option<String> {
            self.machine.clone()
        }
        fn dedupe_key(&self, handle: &TranscriptHandle) -> String {
            self.dedupe_key.clone().unwrap_or_else(|| handle.session_id.clone())
        }
        fn discover(&self, _since: DateTime<Utc>) -> Result<Vec<TranscriptHandle>, JilogReviewError> {
            Ok(vec![TranscriptHandle {
                session_id: self.session_id.clone(),
                path: PathBuf::from("/nonexistent/fixture.jsonl"),
                modified: fixture_modified(),
                reader_name: "fixture".to_string(),
                persona: self.persona.clone(),
                channel: self.channel.clone(),
            }])
        }
        fn load(&self, _handle: &TranscriptHandle) -> Result<Vec<Message>, JilogReviewError> {
            Ok(self.messages.clone())
        }
        fn load_stats(
            &self,
            _handle: &TranscriptHandle,
        ) -> Result<Option<SessionStats>, JilogReviewError> {
            Ok(self.stats.clone())
        }
    }

    /// Tracker that already has the given titles open (and refuses creates).
    struct OpenTitlesTracker {
        titles: Vec<String>,
    }

    impl Tracker for OpenTitlesTracker {
        fn name(&self) -> &str {
            "mock"
        }
        fn create(&self, _signal: &Signal) -> Result<IssueRef, JilogReviewError> {
            Err(JilogReviewError::Tracker("create not expected in this test".into()))
        }
        fn list_open(&self) -> Result<Vec<IssueRef>, JilogReviewError> {
            Ok(self
                .titles
                .iter()
                .map(|t| IssueRef {
                    id: "#1".to_string(),
                    backend: "mock".to_string(),
                    url: None,
                    title: t.clone(),
                })
                .collect())
        }
        fn is_resolved(&self, _issue: &IssueRef) -> Result<bool, JilogReviewError> {
            Ok(false)
        }
    }

    fn correction_messages(context: &str) -> Vec<Message> {
        let msg = |role: &str, text: &str| Message {
            role: Some(role.to_string()),
            content: Some(serde_json::Value::String(text.to_string())),
            name: None,
        };
        vec![msg("assistant", "first"), msg("user", context), msg("assistant", "second")]
    }

    #[test]
    fn run_review_annotates_recurring_signal_with_session_cost() {
        let dir = test_dir("recurrence-cost");
        let context = "no, use the gog cli for calendar";
        let correction = Correction {
            session_id: "sess-r_explore".into(),
            context: context.into(),
            ..Default::default()
        };
        let already_open = signal_title(&Signal::Correction(correction));

        let readers: Vec<Box<dyn Reader>> = vec![Box::new(FixtureReader {
                agent: None, machine: None, dedupe_key: None,
            session_id: "sess-r_explore".into(),
            messages: correction_messages(context),
            stats: Some(SessionStats {
                cost_usd: Some("4.2".into()),
                input_tokens: 100,
                output_tokens: 10,
                role: Some("explore".into()),
                model_costs: BTreeMap::new(),
            }),
            persona: None,
            channel: None,
        })];
        let tracker = OpenTitlesTracker { titles: vec![already_open] };
        let args = ReviewArgs {
            since: Utc::now() - chrono::Duration::days(1),
            digest_dir: dir.clone(),
            processed_file: None,
            date: NaiveDate::from_ymd_opt(2026, 7, 5).unwrap(),
            dry_run: false,
            create_issues: false,
            archive_spend: None,
            workaround_check: None,
            build_commit: None,
        };
        let report = run_review(&readers, &tracker, &args).unwrap();
        assert_eq!(report.corrections.len(), 1);
        let spend = report.spend.as_ref().expect("stats were provided");
        assert_eq!(spend.total_cost_usd, Some(Decimal::from_str("4.2").unwrap()));
        assert_eq!(spend.role_costs.get("explore"), Some(&Decimal::from_str("4.2").unwrap()));

        let body = fs::read_to_string(&report.digest_path).unwrap();
        assert!(
            body.contains("(recurred in sessions totaling $4.20)"),
            "recurrence annotation missing:\n{}",
            body
        );
        assert!(body.contains("## Spend"), "spend section missing:\n{}", body);
        let _ = fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // Fleet dimensions (persona/channel) — stamping, rollup, digest section
    // -----------------------------------------------------------------------

    #[test]
    fn run_review_stamps_dims_and_renders_personas_section() {
        let dir = test_dir("personas");
        // Fleet session with a chat correction (corrective marker present).
        let jibot = FixtureReader {
                agent: None, machine: None, dedupe_key: None,
            session_id: "sess-jibot".into(),
            messages: correction_messages("no, use the gog cli for calendar"),
            stats: None,
            persona: Some("jibot".into()),
            channel: Some("vibez".into()),
        };
        // Fleet session with no signals at all.
        let bifbot = FixtureReader {
                agent: None, machine: None, dedupe_key: None,
            session_id: "sess-bifbot".into(),
            messages: vec![Message {
                role: Some("assistant".into()),
                content: Some(serde_json::Value::String("All systems nominal.".into())),
                name: None,
            }],
            stats: None,
            persona: Some("bifbot".into()),
            channel: Some("BIF Event Director Group".into()),
        };
        // Coding session — must stay dimension-free.
        let coding = FixtureReader {
                agent: None, machine: None, dedupe_key: None,
            session_id: "sess-coding".into(),
            messages: correction_messages("no, use the gog cli for calendar"),
            stats: None,
            persona: None,
            channel: None,
        };
        let readers: Vec<Box<dyn Reader>> =
            vec![Box::new(jibot), Box::new(bifbot), Box::new(coding)];
        let args = ReviewArgs {
            since: Utc::now() - chrono::Duration::days(1),
            digest_dir: dir.clone(),
            processed_file: None,
            date: NaiveDate::from_ymd_opt(2026, 7, 13).unwrap(),
            dry_run: false,
            create_issues: false,
            archive_spend: None,
            workaround_check: None,
            build_commit: None,
        };
        let report = run_review(&readers, &crate::trackers::NoneTracker, &args).unwrap();

        // Signals stamped with dims on the fleet session, None on coding.
        assert_eq!(report.corrections.len(), 2);
        let fleet = report.corrections.iter().find(|c| c.session_id == "sess-jibot").unwrap();
        assert_eq!(fleet.persona.as_deref(), Some("jibot"));
        assert_eq!(fleet.channel.as_deref(), Some("vibez"));
        let code = report.corrections.iter().find(|c| c.session_id == "sess-coding").unwrap();
        assert_eq!(code.persona, None);

        // Rollup counts sessions even when a persona produced no signals.
        assert_eq!(report.personas.len(), 2);
        let jb = &report.personas["jibot@vibez"];
        assert_eq!((jb.sessions, jb.corrections), (1, 1));
        let bif = &report.personas["bifbot@BIF Event Director Group"];
        assert_eq!((bif.sessions, bif.corrections), (1, 0));

        let body = fs::read_to_string(&report.digest_path).unwrap();
        assert!(body.contains("## Personas"), "personas section missing:\n{}", body);
        assert!(
            body.contains("- `jibot@vibez`: 1 corrections, 0 errors, 0 workarounds, 0 deferrals, 0 patterns (1 session(s))"),
            "jibot rollup line missing:\n{}", body
        );
        assert!(
            body.contains("- `bifbot@BIF Event Director Group`: no signals (1 session(s))"),
            "zero-signal persona line missing:\n{}", body
        );
        // Fleet bullet carries the dims prefix; coding bullet is unchanged.
        assert!(
            body.contains("- `jibot@vibez` `sess-jibot` — "),
            "fleet bullet prefix missing:\n{}", body
        );
        assert!(
            body.contains("- `sess-coding` — "),
            "coding bullet must stay prefix-free:\n{}", body
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_review_chat_and_coding_sessions_share_one_detector() {
        // jilog#1xmf: a persona no longer selects a different detector. The
        // same two turns — one polite, one corrective — classify the same
        // in a chat session and a coding session.
        let dir = test_dir("chat-detector");
        let turns = |session: &str, persona: Option<&str>| -> Box<dyn Reader> {
            let msg = |role: &str, text: &str| Message {
                role: Some(role.to_string()),
                content: Some(serde_json::Value::String(text.to_string())),
                name: None,
            };
            Box::new(FixtureReader {
                agent: None, machine: None, dedupe_key: None,
                session_id: session.into(),
                messages: vec![
                    msg("assistant", "a"),
                    msg("user", "thanks, that looks really great"),
                    msg("assistant", "b"),
                    msg("user", "no, that went to the wrong group"),
                    msg("assistant", "c"),
                ],
                stats: None,
                persona: persona.map(String::from),
                channel: persona.map(|_| "vibez".to_string()),
            })
        };
        let readers: Vec<Box<dyn Reader>> =
            vec![turns("sess-chat", Some("jibot")), turns("sess-code", None)];
        let args = ReviewArgs {
            since: Utc::now() - chrono::Duration::days(1),
            digest_dir: dir.clone(),
            processed_file: None,
            date: NaiveDate::from_ymd_opt(2026, 7, 13).unwrap(),
            dry_run: true,
            create_issues: false,
            archive_spend: None,
            workaround_check: None,
            build_commit: None,
        };
        let report = run_review(&readers, &crate::trackers::NoneTracker, &args).unwrap();
        let mut got: Vec<(&str, &str)> = report
            .corrections
            .iter()
            .map(|c| (c.session_id.as_str(), c.context.as_str()))
            .collect();
        got.sort();
        assert_eq!(
            got,
            vec![
                ("sess-chat", "no, that went to the wrong group"),
                ("sess-code", "no, that went to the wrong group"),
            ]
        );
        assert_eq!(report.personas["jibot@vibez"].sessions, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn digest_dims_sanitize_hostile_channel_names() {
        // Channel names are free-form group names: a backtick would close
        // the code span, a newline would inject digest structure.
        let correction = Correction {
            session_id: "s1".into(),
            context: "no, wrong channel entirely".into(),
            persona: Some("jibot".into()),
            channel: Some("vibez`\ninjected".into()),
            agent: None,
            machine: None,
            seat: None,
        };
        let key = persona_key(&correction.persona, &correction.channel).unwrap();
        assert_eq!(key, "jibot@vibez' injected");
        let personas = BTreeMap::from([(
            key,
            PersonaCounts {
                persona: "jibot".into(),
                channel: correction.channel.clone(),
                sessions: 1,
                corrections: 1,
                ..Default::default()
            },
        )]);
        let body = render_digest(
            "2026-07-13", &[correction], &[], &[], &[], &[], &HashMap::new(),
            None, None, &HashMap::new(), &no_issues(), &personas,
        );
        assert!(
            body.contains("- `jibot@vibez' injected` `s1` — "),
            "sanitized bullet missing:\n{}", body
        );
        assert!(
            body.contains("- `jibot@vibez' injected`: 1 corrections"),
            "sanitized personas line missing:\n{}", body
        );
        assert!(!body.contains("vibez`"), "raw backtick leaked into digest:\n{}", body);
    }

    #[test]
    fn display_keyed_personas_disambiguates_colliding_keys() {
        // persona "jibot" in channel "q&a@hq" vs persona "jibot@q&a" in
        // channel "hq": same display key, distinct tuples — counts must not
        // fold together and both keep their parseable fields.
        let counts = |persona: &str, channel: &str, sessions: usize| PersonaCounts {
            persona: persona.into(),
            channel: Some(channel.into()),
            sessions,
            ..Default::default()
        };
        let tuples = BTreeMap::from([
            (("jibot".to_string(), Some("q&a@hq".to_string())), counts("jibot", "q&a@hq", 1)),
            (("jibot@q&a".to_string(), Some("hq".to_string())), counts("jibot@q&a", "hq", 3)),
        ]);
        let display = display_keyed_personas(tuples);
        assert_eq!(display.len(), 2, "colliding display keys must stay separate");
        assert_eq!(display["jibot@q&a@hq"].persona, "jibot");
        assert_eq!(display["jibot@q&a@hq"].sessions, 1);
        assert_eq!(display["jibot@q&a@hq (2)"].persona, "jibot@q&a");
        assert_eq!(display["jibot@q&a@hq (2)"].sessions, 3);
    }

    #[test]
    fn digest_personas_section_absent_for_coding_only_runs() {
        let body = render_digest(
            "2026-07-13", &[], &[], &[], &[], &[], &HashMap::new(),
            None, None, &HashMap::new(), &no_issues(), &BTreeMap::new(),
        );
        assert!(!body.contains("## Personas"), "no fleet sessions → no Personas section");
    }

    #[test]
    fn run_review_no_recurrence_annotation_for_new_signals() {
        let dir = test_dir("recurrence-none");
        let readers: Vec<Box<dyn Reader>> = vec![Box::new(FixtureReader {
                agent: None, machine: None, dedupe_key: None,
            session_id: "sess-n".into(),
            messages: correction_messages("please stop doing that thing"),
            stats: Some(SessionStats {
                cost_usd: Some("1.0".into()),
                input_tokens: 1,
                output_tokens: 1,
                role: None,
                model_costs: BTreeMap::new(),
            }),
            persona: None,
            channel: None,
        })];
        // Tracker knows about some OTHER title only.
        let tracker = OpenTitlesTracker { titles: vec!["[jilog/error] other: thing".into()] };
        let args = ReviewArgs {
            since: Utc::now() - chrono::Duration::days(1),
            digest_dir: dir.clone(),
            processed_file: None,
            date: NaiveDate::from_ymd_opt(2026, 7, 5).unwrap(),
            dry_run: false,
            create_issues: false,
            archive_spend: None,
            workaround_check: None,
            build_commit: None,
        };
        let report = run_review(&readers, &tracker, &args).unwrap();
        let body = fs::read_to_string(&report.digest_path).unwrap();
        assert!(!body.contains("recurred in sessions totaling"), "digest:\n{}", body);
        // Root session cost lands under "(root)".
        assert!(body.contains("- `(root)`: $1.00"), "digest:\n{}", body);
        let _ = fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // Improvement 4: bidirectional linking annotation
    // -----------------------------------------------------------------------

    #[test]
    fn digest_annotation_appended_to_correction_bullet() {
        let correction = Correction {
            session_id: "0e91a2b4".into(),
            context: "no, use the gog cli for calendar".into(),
            ..Default::default()
        };
        let signal = Signal::Correction(correction.clone());
        let issue_ref = IssueRef {
            id: "#7".to_string(),
            backend: "kata".to_string(),
            url: None,
            title: signal_title(&signal),
        };
        let mut index = HashMap::new();
        index.insert(signal_title(&signal), issue_ref);

        let body = render_digest("2026-05-11", &[correction], &[], &[], &[], &[], &HashMap::new(), None, None, &HashMap::new(), &index, &BTreeMap::new());
        // Annotation must appear at end of bullet line, before newline.
        assert!(
            body.contains("(→ kata#7)"),
            "annotation missing in:\n{}", body
        );
        // Must not produce double-hash.
        assert!(!body.contains("kata##"), "double-hash found in:\n{}", body);
    }

    #[test]
    fn digest_no_annotation_when_issue_index_empty() {
        let correction = Correction {
            session_id: "abc".into(),
            context: "fix it".into(),
            ..Default::default()
        };
        let body = render_digest("2026-05-11", &[correction], &[], &[], &[], &[], &HashMap::new(), None, None, &HashMap::new(), &no_issues(), &BTreeMap::new());
        // Line must end with content then newline — no trailing annotation.
        assert!(!body.contains("(→"), "unexpected annotation in:\n{}", body);
    }

    #[test]
    fn digest_annotation_byte_stable_for_unaffected_lines() {
        // A correction WITH an annotation and one WITHOUT — unaffected line
        // must be byte-identical to the no-annotation render.
        let c_annotated = Correction { session_id: "ann".into(), context: "do this".into(), ..Default::default() };
        let c_plain = Correction { session_id: "pla".into(), context: "plain line".into(), ..Default::default() };

        let signal_annotated = Signal::Correction(c_annotated.clone());
        let issue_ref = IssueRef {
            id: "#3".to_string(),
            backend: "kata".to_string(),
            url: None,
            title: signal_title(&signal_annotated),
        };
        let mut index = HashMap::new();
        index.insert(signal_title(&signal_annotated), issue_ref);

        let body_with = render_digest(
            "2026-05-11",
            &[c_annotated.clone(), c_plain.clone()],
            &[], &[], &[], &[], &HashMap::new(), None, None, &HashMap::new(), &index, &BTreeMap::new(),
        );
        let body_without = render_digest(
            "2026-05-11",
            &[c_annotated.clone(), c_plain.clone()],
            &[], &[], &[], &[], &HashMap::new(), None, None, &HashMap::new(), &no_issues(), &BTreeMap::new(),
        );

        // The plain line must be identical in both renders.
        let plain_line_with = body_with.lines().find(|l| l.contains("plain line")).unwrap();
        let plain_line_without = body_without.lines().find(|l| l.contains("plain line")).unwrap();
        assert_eq!(plain_line_with, plain_line_without, "unaffected line changed");

        // The annotated line must differ (has the annotation).
        let ann_line_with = body_with.lines().find(|l| l.contains("do this")).unwrap();
        let ann_line_without = body_without.lines().find(|l| l.contains("do this")).unwrap();
        assert_ne!(ann_line_with, ann_line_without, "annotated line should differ");
        assert!(ann_line_with.ends_with("(→ kata#3)"), "annotation must be at end of line");
    }

    // -----------------------------------------------------------------------
    // jilog#2hwm — fleet usage rollup: tokens per persona, dollars only when
    // the transcript carried cost
    // -----------------------------------------------------------------------

    #[test]
    fn personas_rollup_carries_tokens_and_optional_cost() {
        let dir = test_dir("personas-usage");
        // Cell-style session: tokens, NO cost field (cell transcripts never
        // carry cost — jilog keeps no price tables).
        let cell = FixtureReader {
                agent: None, machine: None, dedupe_key: None,
            session_id: "sess-cell".into(),
            messages: correction_messages("jibot no, answer in the thread"),
            stats: Some(SessionStats {
                cost_usd: None,
                input_tokens: 12000,
                output_tokens: 300,
                role: None,
                model_costs: BTreeMap::new(),
            }),
            persona: Some("jibot".into()),
            channel: Some("BIF".into()),
        };
        // Priced fleet session: tokens AND cost, no signals.
        let priced = FixtureReader {
                agent: None, machine: None, dedupe_key: None,
            session_id: "sess-priced".into(),
            messages: vec![Message {
                role: Some("assistant".to_string()),
                content: Some(serde_json::Value::String("done".to_string())),
                name: None,
            }],
            stats: Some(SessionStats {
                cost_usd: Some("1.5".into()),
                input_tokens: 800,
                output_tokens: 40,
                role: None,
                model_costs: BTreeMap::new(),
            }),
            persona: Some("akiko".into()),
            channel: None,
        };
        let readers: Vec<Box<dyn Reader>> =
            vec![Box::new(cell), Box::new(priced)];
        let tracker = OpenTitlesTracker { titles: vec![] };
        let args = ReviewArgs {
            since: Utc::now() - chrono::Duration::days(1),
            digest_dir: dir.clone(),
            processed_file: None,
            date: NaiveDate::from_ymd_opt(2026, 8, 26).unwrap(),
            dry_run: false,
            create_issues: false,
            archive_spend: None,
            workaround_check: None,
            build_commit: None,
        };
        let report = run_review(&readers, &tracker, &args).unwrap();

        let jibot = report.personas.get("jibot@BIF").expect("jibot rollup");
        assert_eq!(jibot.input_tokens, 12000);
        assert_eq!(jibot.output_tokens, 300);
        assert_eq!(jibot.cost_usd, None, "cell sessions must stay tokens-only");

        let akiko = report.personas.get("akiko").expect("akiko rollup");
        assert_eq!(akiko.input_tokens, 800);
        assert_eq!(akiko.cost_usd, Some(Decimal::from_str("1.5").unwrap()));
        // A session with messages but no detected signals must still appear
        // in the rollup with its sessions and usage counted. (Sessions with
        // NO messages/events but WITH stats are covered by the stats-only
        // test below.)
        assert_eq!(akiko.sessions, 1);

        let body = fs::read_to_string(&report.digest_path).unwrap();
        assert!(
            body.contains("`jibot@BIF`") && body.contains("12000 in / 300 out tokens"),
            "tokens-only usage suffix missing:\n{}",
            body
        );
        assert!(
            body.contains("800 in / 40 out tokens, $1.50"),
            "priced usage suffix missing:\n{}",
            body
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // jilog#1dvk — retry must survive the since-window: a failed session
    // older than the next run's cutoff is rediscovered via the retry sidecar
    // -----------------------------------------------------------------------

    /// Reader that respects `since`, like every real reader (the plain
    /// FixtureReader ignores it, which is exactly how the aging-out bug
    /// slipped past the first test — fresheyes 2026-08-26).
    struct SinceAwareReader {
        session_id: String,
        modified: DateTime<Utc>,
        messages: Vec<Message>,
    }

    impl Reader for SinceAwareReader {
        fn name(&self) -> &str {
            "since-aware"
        }
        fn discover(&self, since: DateTime<Utc>) -> Result<Vec<TranscriptHandle>, JilogReviewError> {
            if self.modified < since {
                return Ok(vec![]);
            }
            Ok(vec![TranscriptHandle {
                session_id: self.session_id.clone(),
                path: PathBuf::from("/nonexistent/fixture.jsonl"),
                modified: self.modified,
                reader_name: "since-aware".to_string(),
                persona: None,
                channel: None,
            }])
        }
        fn load(&self, _handle: &TranscriptHandle) -> Result<Vec<Message>, JilogReviewError> {
            Ok(self.messages.clone())
        }
    }

    #[test]
    fn retry_survives_since_window_via_sidecar() {
        let dir = test_dir("retry-window");
        let processed_file = dir.join("processed-sessions.txt");
        let retry_file = dir.join("processed-sessions.txt.retry");

        // Session transcript last touched 30h ago.
        let modified = Utc::now() - chrono::Duration::hours(30);
        let readers: Vec<Box<dyn Reader>> = vec![Box::new(SinceAwareReader {
            session_id: "sess-aging".into(),
            modified,
            messages: correction_messages("no, use the gog cli for calendar"),
        })];

        // Run 1: window still covers the session (since = 36h ago); the
        // tracker fails, so the session is unmarked and lands in the sidecar.
        let mut args = ReviewArgs {
            since: Utc::now() - chrono::Duration::hours(36),
            digest_dir: dir.clone(),
            processed_file: Some(processed_file.clone()),
            date: NaiveDate::from_ymd_opt(2026, 8, 26).unwrap(),
            dry_run: false,
            create_issues: true,
            archive_spend: None,
            workaround_check: None,
            build_commit: None,
        };
        let failing = FailForSessionTracker { fail_session: "sess-aging".into() };
        let r1 = run_review(&readers, &failing, &args).unwrap();
        assert_eq!(r1.sessions_scanned, 1);
        assert_eq!(r1.tracker_failures, 1);
        let sidecar = fs::read_to_string(&retry_file).unwrap();
        assert!(sidecar.contains("sess-aging"), "sidecar must record the failure: {}", sidecar);

        // Run 2: tonight's window (since = 24h ago) no longer covers the
        // 30h-old transcript. Without the sidecar widening, the session is
        // gone forever; with it, it is rediscovered and the create retries.
        // An UNRELATED transcript of the same age must NOT ride the widened
        // window in (fresheyes 2026-08-26 round 3).
        args.since = Utc::now() - chrono::Duration::hours(24);
        let readers2: Vec<Box<dyn Reader>> = vec![
            Box::new(SinceAwareReader {
                session_id: "sess-aging".into(),
                modified,
                messages: correction_messages("no, use the gog cli for calendar"),
            }),
            Box::new(SinceAwareReader {
                session_id: "sess-unrelated-old".into(),
                modified,
                messages: correction_messages("no, that path is wrong"),
            }),
        ];
        let healthy = FailForSessionTracker { fail_session: "no-such-session".into() };
        let r2 = run_review(&readers2, &healthy, &args).unwrap();
        assert_eq!(
            r2.sessions_scanned, 1,
            "only the pending retry may be rediscovered past the since cutoff — no backfill (jilog#1dvk)"
        );
        assert_eq!(r2.tracker_failures, 0);
        assert_eq!(r2.created_issues.len(), 1);

        // Sidecar drained; session persisted as processed.
        let sidecar2 = fs::read_to_string(&retry_file).unwrap();
        assert!(!sidecar2.contains("sess-aging"), "sidecar must drain on success: {}", sidecar2);
        let persisted = fs::read_to_string(&processed_file).unwrap();
        assert!(persisted.contains("sess-aging"));

        // Run 3: nothing pending, nothing rediscovered.
        let r3 = run_review(&readers, &healthy, &args).unwrap();
        assert_eq!(r3.sessions_scanned, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Reader with usage stats but NO messages/events — e.g. a source that
    /// only exports counters (fresheyes 2026-08-26 round 4).
    struct StatsOnlyReader {
        session_id: String,
        stats: SessionStats,
        persona: Option<String>,
    }

    impl Reader for StatsOnlyReader {
        fn name(&self) -> &str {
            "stats-only"
        }
        fn discover(&self, _since: DateTime<Utc>) -> Result<Vec<TranscriptHandle>, JilogReviewError> {
            Ok(vec![TranscriptHandle {
                session_id: self.session_id.clone(),
                path: PathBuf::from("/nonexistent/fixture.jsonl"),
                modified: fixture_modified(),
                reader_name: "stats-only".to_string(),
                persona: self.persona.clone(),
                channel: None,
            }])
        }
        fn load(&self, _handle: &TranscriptHandle) -> Result<Vec<Message>, JilogReviewError> {
            Ok(vec![])
        }
        fn load_stats(
            &self,
            _handle: &TranscriptHandle,
        ) -> Result<Option<SessionStats>, JilogReviewError> {
            Ok(Some(self.stats.clone()))
        }
    }

    #[test]
    fn stats_only_session_counts_toward_spend_and_personas() {
        let dir = test_dir("stats-only");
        let readers: Vec<Box<dyn Reader>> = vec![Box::new(StatsOnlyReader {
            session_id: "sess-counters".into(),
            stats: SessionStats {
                cost_usd: None,
                input_tokens: 500,
                output_tokens: 25,
                role: None,
                model_costs: BTreeMap::new(),
            },
            persona: Some("meter".into()),
        })];
        let tracker = OpenTitlesTracker { titles: vec![] };
        let args = ReviewArgs {
            since: Utc::now() - chrono::Duration::days(1),
            digest_dir: dir.clone(),
            processed_file: None,
            date: NaiveDate::from_ymd_opt(2026, 8, 26).unwrap(),
            dry_run: false,
            create_issues: false,
            archive_spend: None,
            workaround_check: None,
            build_commit: None,
        };
        let report = run_review(&readers, &tracker, &args).unwrap();
        assert_eq!(report.sessions_scanned, 1, "stats-only session must be counted");
        let spend = report.spend.expect("stats were provided");
        assert_eq!(spend.input_tokens, 500);
        let meter = report.personas.get("meter").expect("persona rollup entry");
        assert_eq!(meter.sessions, 1);
        assert_eq!(meter.input_tokens, 500);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_sidecar_timestamp_still_rediscovers_old_transcript() {
        // A pending entry with an unparseable timestamp must still widen
        // the window enough to rediscover an old transcript (fresheyes
        // 2026-08-26 round 4: a "now" stamp kept the entry but never
        // widened the window).
        let dir = test_dir("retry-corrupt-ts");
        let processed_file = dir.join("processed-sessions.txt");
        let retry_file = dir.join("processed-sessions.txt.retry");
        fs::write(&retry_file, "not-a-timestamp\tsess-corrupt\n").unwrap();

        let modified = Utc::now() - chrono::Duration::hours(30);
        let readers: Vec<Box<dyn Reader>> = vec![Box::new(SinceAwareReader {
            session_id: "sess-corrupt".into(),
            modified,
            messages: correction_messages("no, use the gog cli for calendar"),
        })];
        let args = ReviewArgs {
            since: Utc::now() - chrono::Duration::hours(24),
            digest_dir: dir.clone(),
            processed_file: Some(processed_file),
            date: NaiveDate::from_ymd_opt(2026, 8, 26).unwrap(),
            dry_run: false,
            create_issues: true,
            archive_spend: None,
            workaround_check: None,
            build_commit: None,
        };
        let healthy = FailForSessionTracker { fail_session: "none".into() };
        let report = run_review(&readers, &healthy, &args).unwrap();
        assert_eq!(
            report.sessions_scanned, 1,
            "corrupt-timestamp retry must still be rediscovered past the since cutoff"
        );
        assert_eq!(report.created_issues.len(), 1);
        assert!(!fs::read_to_string(&retry_file).unwrap().contains("sess-corrupt"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sidecar_names_do_not_collide_across_processed_files() {
        // a.txt and a.log must map to distinct sidecars (fresheyes round 4:
        // with_extension collapsed both onto a.retry.txt).
        let dir = test_dir("sidecar-isolation");
        for name in ["a.txt", "a.log"] {
            let readers: Vec<Box<dyn Reader>> = vec![Box::new(SinceAwareReader {
                session_id: format!("sess-{}", name),
                modified: Utc::now() - chrono::Duration::hours(1),
                messages: correction_messages("no, that is the wrong file entirely"),
            })];
            let args = ReviewArgs {
                since: Utc::now() - chrono::Duration::days(1),
                digest_dir: dir.clone(),
                processed_file: Some(dir.join(name)),
                date: NaiveDate::from_ymd_opt(2026, 8, 26).unwrap(),
                dry_run: false,
                create_issues: true,
                archive_spend: None,
                workaround_check: None,
                build_commit: None,
            };
            let failing = FailForSessionTracker { fail_session: format!("sess-{}", name) };
            run_review(&readers, &failing, &args).unwrap();
        }
        let a_txt = fs::read_to_string(dir.join("a.txt.retry")).unwrap();
        let a_log = fs::read_to_string(dir.join("a.log.retry")).unwrap();
        assert!(a_txt.contains("sess-a.txt") && !a_txt.contains("sess-a.log"));
        assert!(a_log.contains("sess-a.log") && !a_log.contains("sess-a.txt"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_retry_not_consumed_by_creates_disabled_run() {
        // fresheyes 2026-08-26 round 2: a run without --create-issues used
        // to rediscover the pending session, mark it processed, and
        // truncate the sidecar — permanently dropping the unfiled signals.
        let dir = test_dir("retry-carry-forward");
        let processed_file = dir.join("processed-sessions.txt");
        let retry_file = dir.join("processed-sessions.txt.retry");

        let modified = Utc::now() - chrono::Duration::hours(3);
        let readers: Vec<Box<dyn Reader>> = vec![Box::new(SinceAwareReader {
            session_id: "sess-pending".into(),
            modified,
            messages: correction_messages("no, use the gog cli for calendar"),
        })];

        // Run 1: creates on, tracker down → pending.
        let mut args = ReviewArgs {
            since: Utc::now() - chrono::Duration::hours(24),
            digest_dir: dir.clone(),
            processed_file: Some(processed_file.clone()),
            date: NaiveDate::from_ymd_opt(2026, 8, 26).unwrap(),
            dry_run: false,
            create_issues: true,
            archive_spend: None,
            workaround_check: None,
            build_commit: None,
        };
        let failing = FailForSessionTracker { fail_session: "sess-pending".into() };
        run_review(&readers, &failing, &args).unwrap();
        assert!(fs::read_to_string(&retry_file).unwrap().contains("sess-pending"));

        // Run 2: creates DISABLED. The session is rediscovered and scanned,
        // but the pending retry must survive: sidecar keeps the entry, and
        // the session is not persisted as processed.
        args.create_issues = false;
        let healthy = FailForSessionTracker { fail_session: "none".into() };
        let r2 = run_review(&readers, &healthy, &args).unwrap();
        assert_eq!(r2.sessions_scanned, 1);
        assert!(
            fs::read_to_string(&retry_file).unwrap().contains("sess-pending"),
            "creates-disabled run must not consume the pending retry"
        );
        assert!(
            !fs::read_to_string(&processed_file).unwrap().contains("sess-pending"),
            "pending session must stay unprocessed until creates actually run"
        );

        // Run 3: reader outage — the session is not discovered at all.
        // The sidecar entry must still be carried forward.
        let dark_readers: Vec<Box<dyn Reader>> = vec![];
        args.create_issues = true;
        run_review(&dark_readers, &healthy, &args).unwrap();
        assert!(
            fs::read_to_string(&retry_file).unwrap().contains("sess-pending"),
            "undiscovered pending session must carry forward"
        );

        // Run 4: creates on, session rediscovered, tracker healthy →
        // resolved: filed, processed, sidecar drained.
        let r4 = run_review(&readers, &healthy, &args).unwrap();
        assert_eq!(r4.created_issues.len(), 1);
        assert!(!fs::read_to_string(&retry_file).unwrap().contains("sess-pending"));
        assert!(fs::read_to_string(&processed_file).unwrap().contains("sess-pending"));
        let _ = fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // jilog#1dvk — failed tracker creates must not persist processed state
    // -----------------------------------------------------------------------

    /// Tracker whose create() fails for signals from one session and
    /// succeeds for everything else.
    struct FailForSessionTracker {
        fail_session: String,
    }

    impl Tracker for FailForSessionTracker {
        fn name(&self) -> &str {
            "mock"
        }
        fn create(&self, signal: &Signal) -> Result<IssueRef, JilogReviewError> {
            if signal.session_id() == self.fail_session {
                Err(JilogReviewError::Tracker("daemon unreachable (simulated)".into()))
            } else {
                Ok(IssueRef {
                    id: "#ok1".to_string(),
                    backend: "mock".to_string(),
                    url: None,
                    title: signal_title(signal),
                })
            }
        }
        fn list_open(&self) -> Result<Vec<IssueRef>, JilogReviewError> {
            Ok(vec![])
        }
        fn is_resolved(&self, _issue: &IssueRef) -> Result<bool, JilogReviewError> {
            Ok(false)
        }
    }

    #[test]
    fn failed_tracker_creates_leave_session_unprocessed_for_retry() {
        let dir = test_dir("tracker-retry");
        let processed_file = dir.join("processed-sessions.txt");

        let readers: Vec<Box<dyn Reader>> = vec![
            Box::new(FixtureReader {
                agent: None, machine: None, dedupe_key: None,
                session_id: "sess-ok".into(),
                messages: correction_messages("no, use the gog cli for calendar"),
                stats: None,
                persona: None,
                channel: None,
            }),
            Box::new(FixtureReader {
                agent: None, machine: None, dedupe_key: None,
                session_id: "sess-bad".into(),
                messages: correction_messages("no, stop rewriting the config"),
                stats: None,
                persona: None,
                channel: None,
            }),
        ];
        let tracker = FailForSessionTracker { fail_session: "sess-bad".into() };
        let args = ReviewArgs {
            since: Utc::now() - chrono::Duration::days(1),
            digest_dir: dir.clone(),
            processed_file: Some(processed_file.clone()),
            date: NaiveDate::from_ymd_opt(2026, 8, 26).unwrap(),
            dry_run: false,
            create_issues: true,
            archive_spend: None,
            workaround_check: None,
            build_commit: None,
        };

        let report = run_review(&readers, &tracker, &args).unwrap();
        assert_eq!(report.sessions_scanned, 2);
        assert_eq!(report.tracker_failures, 1, "one create must have failed");
        assert_eq!(report.created_issues.len(), 1, "the other create succeeded");

        let persisted = fs::read_to_string(&processed_file).unwrap();
        assert!(
            persisted.contains("sess-ok"),
            "successful session must be persisted as processed: {}",
            persisted
        );
        assert!(
            !persisted.contains("sess-bad"),
            "failed session must NOT be persisted (jilog#1dvk): {}",
            persisted
        );

        // Second run with a healthy tracker: only the failed session is
        // rescanned, and its create retries.
        let tracker2 = FailForSessionTracker { fail_session: "no-such-session".into() };
        let report2 = run_review(&readers, &tracker2, &args).unwrap();
        assert_eq!(report2.sessions_scanned, 1, "only sess-bad should be rescanned");
        assert_eq!(report2.tracker_failures, 0);
        assert_eq!(report2.created_issues.len(), 1);

        let persisted2 = fs::read_to_string(&processed_file).unwrap();
        assert!(persisted2.contains("sess-ok") && persisted2.contains("sess-bad"));

        // The retry-only second run must NOT have overwritten the same-date
        // digest: run 1's digest recorded BOTH sessions' signals (fresheyes
        // 2026-08-26 round 3).
        let digest = fs::read_to_string(&report.digest_path).unwrap();
        assert!(
            digest.contains("use the gog cli") && digest.contains("stop rewriting the config"),
            "retry-only rerun overwrote the fuller same-date digest:\n{}",
            digest
        );
        let _ = fs::remove_dir_all(&dir);
    }
    #[test]
    fn seat_prefix_preserves_fleet_dimensions_and_sanitizes() {
        assert_eq!(
            dims_prefix(
                &Some("bot".into()),
                &Some("chat".into()),
                &Some("seat`\t\n01".into()),
                &None,
                &None,
            ),
            "`bot@chat` `seat:seat'  01` "
        );
        assert_eq!(
            dims_prefix(
                &None,
                &None,
                &None,
                &Some("cowork".into()),
                &Some("mac`1\n".into()),
            ),
            "`agent:cowork` `machine:mac'1 ` "
        );
    }

    // -----------------------------------------------------------------------
    // Archive spend block (jilog#heyg)
    // -----------------------------------------------------------------------

    fn sample_archive_spend() -> crate::archive_spend::ArchiveSpend {
        use crate::archive_spend::{ArchiveSpend, PeriodSpend};
        let d = |s: &str| Decimal::from_str(s).unwrap();
        let mut week = PeriodSpend { total_usd: d("2101.5"), days: 7, ..Default::default() };
        week.agents.insert("codex".into(), d("1300.25"));
        week.agents.insert("claude".into(), d("800.25"));
        week.agents.insert("cowork".into(), d("1"));
        for (m, c) in [
            ("gpt-6-astra", "900"),
            ("claude-opus-5", "700.5"),
            ("gpt-5.6-sol", "400"),
            ("claude-haiku-4-5-20251001", "60"),
            ("m5", "30"),
            ("m6", "11"),
        ] {
            week.models.insert(m.into(), d(c));
        }
        let mut yesterday = PeriodSpend { total_usd: d("332.138392"), days: 1, ..Default::default() };
        yesterday.agents.insert("codex".into(), d("224.55406"));
        yesterday.agents.insert("claude".into(), d("104.943456"));
        yesterday.agents.insert("cowork".into(), d("2.640876"));
        ArchiveSpend {
            yesterday: Some(yesterday),
            week,
            week_from: NaiveDate::from_ymd_opt(2026, 9, 9).unwrap(),
            week_to: NaiveDate::from_ymd_opt(2026, 9, 15).unwrap(),
            timezone: "Asia/Thimphu".into(),
        }
    }

    #[test]
    fn digest_archive_spend_block_renders_after_observed_spend() {
        let archive = sample_archive_spend();
        let body = render_digest(
            "2026-09-16", &[], &[], &[], &[], &[], &HashMap::new(),
            None, Some(&archive), &HashMap::new(), &no_issues(), &BTreeMap::new(),
        );
        let expected = "## Spend\n\n### Archive spend (agentsview)\n\n\
- **Yesterday (2026-09-15)**: $332.138392 — codex $224.55406, claude $104.943456, cowork $2.640876\n\
- **Trailing 7d (2026-09-09 – 2026-09-15, days in Asia/Thimphu)**: $2101.50 across 7 day(s) — codex $1300.25, claude $800.25, cowork $1.00\n\
- **Top models (7d)**: `gpt-6-astra` $900.00, `claude-opus-5` $700.50, `gpt-5.6-sol` $400.00, `claude-haiku-4-5-20251001` $60.00, `m5` $30.00\n\n";
        assert!(body.ends_with(expected), "archive block:\n{body}");
        // With observed stats too: the observed block is unchanged and comes first.
        let spend = SpendSummary { sessions_with_stats: 2, input_tokens: 10, output_tokens: 5, ..Default::default() };
        let body = render_digest(
            "2026-09-16", &[], &[], &[], &[], &[], &HashMap::new(),
            Some(&spend), Some(&archive), &HashMap::new(), &no_issues(), &BTreeMap::new(),
        );
        assert!(
            body.contains("## Spend\n\n- **Total**: no cost data (2 session(s) with usage; unpriced models)\n- **Tokens**: 10 in / 5 out\n\n### Archive spend (agentsview)\n"),
            "{body}"
        );
        // Yesterday absent; a week without per-agent rows has no separator.
        let mut no_yesterday = archive.clone();
        no_yesterday.yesterday = None;
        no_yesterday.week.agents.clear();
        let body = render_digest(
            "2026-09-16", &[], &[], &[], &[], &[], &HashMap::new(),
            None, Some(&no_yesterday), &HashMap::new(), &no_issues(), &BTreeMap::new(),
        );
        assert!(body.contains("- **Yesterday (2026-09-15)**: no archive rows\n"), "{body}");
        assert!(
            body.contains("- **Trailing 7d (2026-09-09 – 2026-09-15, days in Asia/Thimphu)**: $2101.50 across 7 day(s)\n"),
            "{body}"
        );
    }

    #[test]
    fn preserved_digest_does_not_report_archive_spend() {
        // First run writes the digest (no archive block). A same-date rerun
        // with nothing new to scan preserves that file, so the report must
        // not carry the freshly fetched block the file does not have.
        let dir = test_dir("preserved-archive-spend");
        let processed = dir.join("processed.txt");
        std::fs::create_dir_all(&dir).unwrap();
        let readers: Vec<Box<dyn Reader>> = vec![Box::new(FixtureReader {
            session_id: "s-preserved".into(),
            messages: correction_messages("no, wrong branch"),
            stats: None,
            persona: None,
            channel: None,
            agent: None,
            machine: None,
            dedupe_key: None,
        })];
        let mut args = ReviewArgs {
            since: Utc::now() - chrono::Duration::days(1),
            digest_dir: dir.clone(),
            processed_file: Some(processed),
            date: NaiveDate::from_ymd_opt(2026, 9, 16).unwrap(),
            dry_run: false,
            create_issues: false,
            archive_spend: None,
            workaround_check: None,
            build_commit: None,
        };
        let first = run_review(&readers, &crate::trackers::NoneTracker, &args).unwrap();
        assert_eq!(first.sessions_scanned, 1);
        args.archive_spend = Some(sample_archive_spend());
        let second = run_review(&readers, &crate::trackers::NoneTracker, &args).unwrap();
        assert_eq!(second.sessions_scanned, 0, "already processed");
        assert!(second.archive_spend.is_none(), "digest preserved → no block reported");
        let body = std::fs::read_to_string(&second.digest_path).unwrap();
        assert!(!body.contains("Archive spend"), "{body}");
        // A dry run writes nothing, so the report is the only output and
        // carries the block.
        args.dry_run = true;
        let dry = run_review(&readers, &crate::trackers::NoneTracker, &args).unwrap();
        assert!(dry.archive_spend.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn digest_without_archive_spend_is_unchanged() {
        let body = render_digest(
            "2026-09-16", &[], &[], &[], &[], &[], &HashMap::new(),
            None, None, &HashMap::new(), &no_issues(), &BTreeMap::new(),
        );
        assert!(!body.contains("## Spend"), "{body}");
        assert!(body.ends_with("## Patterns\n\n_No patterns detected._\n\n"), "{body}");
    }

    // -----------------------------------------------------------------------
    // Agent + machine tags and cross-reader dedupe (jilog#heyg)
    // -----------------------------------------------------------------------

    #[test]
    fn agent_and_machine_tags_are_stamped_and_rendered() {
        let dir = test_dir("machine-tag");
        let readers: Vec<Box<dyn Reader>> = vec![Box::new(FixtureReader {
            session_id: "a37ffc87-2799-4a09-830b-a92fde71d768".into(),
            messages: correction_messages("no, use the other path"),
            stats: None,
            persona: None,
            channel: None,
            agent: Some("claude".into()),
            machine: Some("macazbd".into()),
            dedupe_key: None,
        })];
        let args = ReviewArgs {
            since: Utc::now() - chrono::Duration::days(1),
            digest_dir: dir.clone(),
            processed_file: None,
            date: NaiveDate::from_ymd_opt(2026, 9, 16).unwrap(),
            dry_run: false,
            create_issues: false,
            archive_spend: None,
            workaround_check: None,
            build_commit: None,
        };
        let report = run_review(&readers, &crate::trackers::NoneTracker, &args).unwrap();
        assert_eq!(report.corrections[0].agent.as_deref(), Some("claude"));
        assert_eq!(report.corrections[0].machine.as_deref(), Some("macazbd"));
        let body = std::fs::read_to_string(&report.digest_path).unwrap();
        assert!(
            body.contains("- `agent:claude` `machine:macazbd` `a37ffc87-2799-4a09-830b-a92fde71d768` — 'no, use the other path'"),
            "{body}"
        );
        // JSON: absent fields are not serialized, present ones are.
        let json = serde_json::to_string(&report.corrections[0]).unwrap();
        assert!(json.contains("\"agent\":\"claude\"") && json.contains("\"machine\":\"macazbd\""), "{json}");
        let bare = Correction { session_id: "s".into(), context: "c".into(), ..Default::default() };
        let json = serde_json::to_string(&bare).unwrap();
        assert!(!json.contains("agent") && !json.contains("machine"), "{json}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dedupe_key_skips_a_session_seen_through_two_readers() {
        let dir = test_dir("dedupe-key");
        let processed = dir.join("processed.txt");
        std::fs::create_dir_all(&dir).unwrap();
        let raw = FixtureReader {
            session_id: "rollout-2026-09-16T00-00-00-00000000-0000-4000-8000-000000000001".into(),
            messages: correction_messages("no, wrong branch"),
            stats: None,
            persona: None,
            channel: None,
            agent: None,
            machine: None,
            dedupe_key: Some("00000000-0000-4000-8000-000000000001".into()),
        };
        let archive = FixtureReader {
            session_id: "codex:00000000-0000-4000-8000-000000000001".into(),
            messages: correction_messages("no, wrong branch"),
            stats: None,
            persona: None,
            channel: None,
            agent: Some("codex".into()),
            machine: Some("macazbd".into()),
            dedupe_key: Some("00000000-0000-4000-8000-000000000001".into()),
        };
        let readers: Vec<Box<dyn Reader>> = vec![Box::new(raw), Box::new(archive)];
        let args = ReviewArgs {
            since: Utc::now() - chrono::Duration::days(1),
            digest_dir: dir.clone(),
            processed_file: Some(processed.clone()),
            date: NaiveDate::from_ymd_opt(2026, 9, 16).unwrap(),
            dry_run: false,
            create_issues: false,
            archive_spend: None,
            workaround_check: None,
            build_commit: None,
        };
        let report = run_review(&readers, &crate::trackers::NoneTracker, &args).unwrap();
        assert_eq!(report.sessions_scanned, 1, "the archive copy is skipped in-run");
        assert_eq!(report.corrections.len(), 1);
        assert_eq!(report.corrections[0].machine, None, "the raw reader won");
        let saved = std::fs::read_to_string(&processed).unwrap();
        assert!(
            saved.lines().any(|l| l == "00000000-0000-4000-8000-000000000001"),
            "key persisted as its own line: {saved}"
        );
        assert!(saved
            .lines()
            .any(|l| l == "rollout-2026-09-16T00-00-00-00000000-0000-4000-8000-000000000001"));
        // Next run: only the archive reader is configured; the persisted key skips it.
        let archive_only: Vec<Box<dyn Reader>> = vec![Box::new(FixtureReader {
            session_id: "codex:00000000-0000-4000-8000-000000000001".into(),
            messages: correction_messages("no, wrong branch"),
            stats: None,
            persona: None,
            channel: None,
            agent: Some("codex".into()),
            machine: Some("macazbd".into()),
            dedupe_key: Some("00000000-0000-4000-8000-000000000001".into()),
        })];
        let report = run_review(&archive_only, &crate::trackers::NoneTracker, &args).unwrap();
        assert_eq!(report.sessions_scanned, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tracker_failure_unmarks_the_session_and_its_alias() {
        let dir = test_dir("dedupe-retry");
        let processed = dir.join("processed.txt");
        std::fs::create_dir_all(&dir).unwrap();
        let readers: Vec<Box<dyn Reader>> = vec![Box::new(FixtureReader {
            session_id: "codex:00000000-0000-4000-8000-000000000002".into(),
            messages: correction_messages("no, wrong branch"),
            stats: None,
            persona: None,
            channel: None,
            agent: Some("codex".into()),
            machine: None,
            dedupe_key: Some("00000000-0000-4000-8000-000000000002".into()),
        })];
        let args = ReviewArgs {
            since: Utc::now() - chrono::Duration::days(1),
            digest_dir: dir.clone(),
            processed_file: Some(processed.clone()),
            date: NaiveDate::from_ymd_opt(2026, 9, 16).unwrap(),
            dry_run: false,
            create_issues: true,
            archive_spend: None,
            workaround_check: None,
            build_commit: None,
        };
        // OpenTitlesTracker refuses every create → tracker failure → session unmarked.
        let report = run_review(&readers, &OpenTitlesTracker { titles: vec![] }, &args).unwrap();
        assert_eq!(report.tracker_failures, 1);
        let saved = std::fs::read_to_string(&processed).unwrap();
        assert!(
            !saved.contains("00000000-0000-4000-8000-000000000002"),
            "neither the id nor the alias may stay processed: {saved}"
        );
        // The retried run scans it again.
        let report = run_review(&readers, &OpenTitlesTracker { titles: vec![] }, &args).unwrap();
        assert_eq!(report.sessions_scanned, 1, "retry rescans the session");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // jilog#1xmf — signal ledger: one count and one filing per signal
    // -----------------------------------------------------------------------

    /// Tracker that records every create and fails those whose correction
    /// context is in `fail_contexts`.
    struct CountingTracker {
        fail_contexts: Vec<String>,
        created: std::sync::Mutex<Vec<String>>,
    }

    impl CountingTracker {
        fn new(fail: &[&str]) -> Self {
            Self {
                fail_contexts: fail.iter().map(|s| s.to_string()).collect(),
                created: std::sync::Mutex::new(Vec::new()),
            }
        }
        fn creates(&self) -> Vec<String> {
            self.created.lock().unwrap().clone()
        }
    }

    impl Tracker for CountingTracker {
        fn name(&self) -> &str {
            "counting"
        }
        fn create(&self, signal: &Signal) -> Result<IssueRef, JilogReviewError> {
            let context = match signal {
                Signal::Correction(c) => c.context.clone(),
                other => signal_title(other),
            };
            if self.fail_contexts.contains(&context) {
                return Err(JilogReviewError::Tracker("simulated failure".into()));
            }
            self.created.lock().unwrap().push(context);
            Ok(IssueRef {
                id: "#c1".into(),
                backend: "counting".into(),
                url: None,
                title: signal_title(signal),
            })
        }
        fn list_open(&self) -> Result<Vec<IssueRef>, JilogReviewError> {
            Ok(vec![])
        }
        fn is_resolved(&self, _issue: &IssueRef) -> Result<bool, JilogReviewError> {
            Ok(false)
        }
    }

    fn multi_correction_messages(contexts: &[&str]) -> Vec<Message> {
        let msg = |role: &str, text: &str| Message {
            role: Some(role.to_string()),
            content: Some(serde_json::Value::String(text.to_string())),
            name: None,
        };
        let mut out = vec![msg("assistant", "start")];
        for c in contexts {
            out.push(msg("user", c));
            out.push(msg("assistant", "reply"));
        }
        out
    }

    fn fixture(session: &str, contexts: &[&str]) -> Vec<Box<dyn Reader>> {
        vec![Box::new(FixtureReader {
            agent: None,
            machine: None,
            dedupe_key: None,
            session_id: session.into(),
            messages: multi_correction_messages(contexts),
            stats: None,
            persona: None,
            channel: None,
        })]
    }

    fn ledger_args(dir: &Path, date: &str, create_issues: bool) -> ReviewArgs {
        ReviewArgs {
            since: Utc::now() - chrono::Duration::days(1),
            digest_dir: dir.to_path_buf(),
            processed_file: Some(dir.join("processed-sessions.txt")),
            date: NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap(),
            dry_run: false,
            create_issues,
            archive_spend: None,
            workaround_check: None,
            build_commit: None,
        }
    }

    fn clear_processed(dir: &Path) {
        let _ = fs::remove_file(dir.join("processed-sessions.txt"));
    }

    fn digest_for(dir: &Path, date: &str) -> String {
        fs::read_to_string(crate::util::digest_file_path(dir, date)).unwrap()
    }

    const C1: &str = "no, use the staging database";
    const C2: &str = "revert the change to the parser";

    #[test]
    fn rescan_next_night_counts_and_files_once() {
        let dir = test_dir("ledger-rescan");
        let readers = fixture("sess-1", &[C1, C2]);
        let tracker = CountingTracker::new(&[]);

        let r1 = run_review(&readers, &tracker, &ledger_args(&dir, "2026-10-12", true)).unwrap();
        assert_eq!(r1.corrections.len(), 2);
        assert_eq!(tracker.creates().len(), 2);

        // Next night, with a window that covers the first run's date.
        let window_start = |a: &mut ReviewArgs| {
            a.since = chrono::DateTime::parse_from_rfc3339("2026-10-12T00:00:00Z").unwrap().with_timezone(&Utc);
        };
        // First, without a rescan: the processed file skips the session,
        // yet the window total still holds its two signals.
        let mut quiet = ledger_args(&dir, "2026-10-13", true);
        window_start(&mut quiet);
        let rq = run_review(&readers, &tracker, &quiet).unwrap();
        assert_eq!(rq.sessions_scanned, 0);
        assert_eq!(rq.detected.as_ref().unwrap().corrections, 0);
        assert_eq!(rq.in_window.as_ref().unwrap().corrections, 2);
        let body = digest_for(&dir, "2026-10-13");
        assert!(body.contains("\ncorrections_in_window: 2\n"), "{body}");

        // Force a rescan the next night (the retry/render paths do this).
        clear_processed(&dir);
        let mut args2 = ledger_args(&dir, "2026-10-14", true);
        window_start(&mut args2);
        let r2 = run_review(&readers, &tracker, &args2).unwrap();
        assert_eq!(r2.sessions_scanned, 1);
        assert_eq!(r2.corrections.len(), 0, "nothing new on the rescan");
        assert_eq!(r2.detected.as_ref().unwrap().corrections, 2);
        assert_eq!(tracker.creates().len(), 2, "no second create");
        assert_eq!(r2.in_window.as_ref().unwrap().corrections, 2, "not double counted");
        let body = digest_for(&dir, "2026-10-14");
        assert!(body.contains("\ncorrections: 0\n"), "{body}");
        assert!(body.contains("\ncorrections_detected: 2\n"), "{body}");
        assert!(body.contains("\ncorrections_in_window: 2\n"), "{body}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_create_is_retried_without_recount() {
        let dir = test_dir("ledger-failed-create");
        let readers = fixture("sess-1", &[C1, C2]);
        let failing = CountingTracker::new(&[C2]);
        let r1 = run_review(&readers, &failing, &ledger_args(&dir, "2026-10-12", true)).unwrap();
        assert_eq!(r1.corrections.len(), 2, "both rendered on the first night");
        assert_eq!(failing.creates(), vec![C1.to_string()]);

        // Next night the session is rescanned through `.retry`.
        let healthy = CountingTracker::new(&[]);
        let r2 = run_review(&readers, &healthy, &ledger_args(&dir, "2026-10-13", true)).unwrap();
        assert_eq!(r2.sessions_scanned, 1);
        assert_eq!(r2.corrections.len(), 0, "the failed signal is not recounted");
        assert_eq!(healthy.creates(), vec![C2.to_string()], "only the unfiled signal is offered");
        assert!(digest_for(&dir, "2026-10-13").contains("\ncorrections: 0\n"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn creates_disabled_run_does_not_mark_filed() {
        let dir = test_dir("ledger-creates-off");
        let readers = fixture("sess-1", &[C1]);
        let tracker = CountingTracker::new(&[]);
        run_review(&readers, &tracker, &ledger_args(&dir, "2026-10-12", false)).unwrap();
        assert!(tracker.creates().is_empty());
        let ledger = fs::read_to_string(dir.join("processed-sessions.txt.signals")).unwrap();
        assert!(ledger.contains("\tc\t"), "counted only: {ledger}");

        clear_processed(&dir);
        let r2 = run_review(&readers, &tracker, &ledger_args(&dir, "2026-10-13", true)).unwrap();
        assert_eq!(r2.corrections.len(), 0, "already counted");
        assert_eq!(tracker.creates(), vec![C1.to_string()], "offered and filed now");
        let ledger = fs::read_to_string(dir.join("processed-sessions.txt.signals")).unwrap();
        assert!(ledger.contains("\tcf\t"), "{ledger}");
        let _ = fs::remove_dir_all(&dir);
    }

    fn aging_reader(modified: DateTime<Utc>, contexts: &[&str]) -> Vec<Box<dyn Reader>> {
        vec![Box::new(SinceAwareReader {
            session_id: "sess-aging".into(),
            modified,
            messages: multi_correction_messages(contexts),
        })]
    }

    #[test]
    fn digest_write_failure_keeps_filed_and_rerenders() {
        let dir = test_dir("ledger-digest-fail");
        let digest_dir = dir.join("digests");
        fs::write(&digest_dir, "occupied").unwrap();
        let modified = Utc::now() - chrono::Duration::hours(30);
        let readers = aging_reader(modified, &[C1]);
        let tracker = CountingTracker::new(&[]);
        let mut args = ledger_args(&dir, "2026-10-12", true);
        args.digest_dir = digest_dir.clone();
        args.since = modified - chrono::Duration::hours(1);
        assert!(run_review(&readers, &tracker, &args).is_err(), "digest write must fail");
        assert_eq!(tracker.creates().len(), 1);
        let ledger = fs::read_to_string(dir.join("processed-sessions.txt.signals")).unwrap();
        assert!(ledger.contains("\tf\t"), "filed, not counted: {ledger}");
        assert!(fs::read_to_string(dir.join("processed-sessions.txt.render")).unwrap().contains("sess-aging"));

        // Next night: the window starts after the session's last change.
        fs::remove_file(&digest_dir).unwrap();
        let mut args2 = ledger_args(&dir, "2026-10-13", true);
        args2.digest_dir = digest_dir.clone();
        args2.since = Utc::now() - chrono::Duration::hours(2);
        // Without `.render` the window alone finds nothing.
        let bare = test_dir("ledger-digest-fail-bare");
        let mut bare_args = ledger_args(&bare, "2026-10-13", true);
        bare_args.since = args2.since;
        let rb = run_review(&readers, &CountingTracker::new(&[]), &bare_args).unwrap();
        assert_eq!(rb.sessions_scanned, 0);

        let r2 = run_review(&readers, &tracker, &args2).unwrap();
        assert_eq!(r2.sessions_scanned, 1, "rediscovered through .render");
        assert_eq!(r2.corrections.len(), 1, "rendered now");
        assert_eq!(tracker.creates().len(), 1, "not refiled");
        assert!(fs::read_to_string(dir.join("processed-sessions.txt.render")).unwrap().trim().is_empty());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&bare);
    }

    #[test]
    fn render_entry_resolves_without_creates() {
        let dir = test_dir("ledger-render-creates-off");
        let digest_dir = dir.join("digests");
        fs::write(&digest_dir, "occupied").unwrap();
        let modified = Utc::now() - chrono::Duration::hours(30);
        let readers = aging_reader(modified, &[C1]);
        let tracker = CountingTracker::new(&[]);
        let mut args = ledger_args(&dir, "2026-10-12", false);
        args.digest_dir = digest_dir.clone();
        args.since = modified - chrono::Duration::hours(1);
        assert!(run_review(&readers, &tracker, &args).is_err());

        fs::remove_file(&digest_dir).unwrap();
        let mut args2 = ledger_args(&dir, "2026-10-13", false);
        args2.digest_dir = digest_dir.clone();
        args2.since = Utc::now() - chrono::Duration::hours(2);
        let r2 = run_review(&readers, &tracker, &args2).unwrap();
        assert_eq!(r2.corrections.len(), 1);
        assert!(fs::read_to_string(dir.join("processed-sessions.txt.render")).unwrap().trim().is_empty());
        assert!(fs::read_to_string(dir.join("processed-sessions.txt")).unwrap().contains("sess-aging"));
        // A third run finds nothing pending.
        let r3 = run_review(&readers, &tracker, &args2).unwrap();
        assert_eq!(r3.sessions_scanned, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_date_retry_only_run_with_new_signal_is_not_lost() {
        let dir = test_dir("ledger-same-date");
        let tracker1 = CountingTracker::new(&[C2]);
        // Run 1: two sessions; sess-b's create fails, so it goes to .retry.
        let mut readers: Vec<Box<dyn Reader>> = fixture("sess-a", &[C1]);
        readers.extend(fixture("sess-b", &[C2]));
        run_review(&readers, &tracker1, &ledger_args(&dir, "2026-10-12", true)).unwrap();
        let first = digest_for(&dir, "2026-10-12");
        assert!(first.contains(C1) && first.contains(C2));

        // Run 2, same date: sess-b gained a new correction; retry-only run.
        const C3: &str = "you missed the second call site";
        let readers2: Vec<Box<dyn Reader>> = fixture("sess-b", &[C2, C3]);
        let tracker2 = CountingTracker::new(&[]);
        let r2 = run_review(&readers2, &tracker2, &ledger_args(&dir, "2026-10-12", true)).unwrap();
        assert_eq!(r2.sessions_scanned, 1);
        assert_eq!(digest_for(&dir, "2026-10-12"), first, "digest preserved");
        assert!(fs::read_to_string(dir.join("processed-sessions.txt.render")).unwrap().contains("sess-b"));
        assert!(!fs::read_to_string(dir.join("processed-sessions.txt")).unwrap().contains("sess-b"));

        // Run 3, same date: sess-b pending only through .render → preserved.
        assert!(fs::read_to_string(dir.join("processed-sessions.txt.retry")).unwrap().trim().is_empty());
        run_review(&readers2, &tracker2, &ledger_args(&dir, "2026-10-12", true)).unwrap();
        assert_eq!(digest_for(&dir, "2026-10-12"), first, "still preserved");

        // Run 4, next date: the new signal is rendered once, nothing refiled.
        let before = tracker2.creates().len();
        let r4 = run_review(&readers2, &tracker2, &ledger_args(&dir, "2026-10-13", true)).unwrap();
        let ctx: Vec<&str> = r4.corrections.iter().map(|c| c.context.as_str()).collect();
        assert_eq!(ctx, vec![C3]);
        assert_eq!(tracker2.creates().len(), before);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_entry_with_nothing_new_resolves() {
        // A `.render` entry whose signals are already counted (say a step-4
        // `.render` save failed after the ledger save) must clear on the
        // next scan instead of re-queuing the session every run.
        let dir = test_dir("ledger-render-stale");
        let readers = fixture("sess-1", &[C1]);
        let tracker = CountingTracker::new(&[]);
        run_review(&readers, &tracker, &ledger_args(&dir, "2026-10-12", true)).unwrap();
        let ledger = fs::read_to_string(dir.join("processed-sessions.txt.signals")).unwrap();
        assert!(ledger.contains("\tcf\t"), "{ledger}");
        // Simulate the stale state: session listed in `.render`, not processed.
        RetrySessions::save_entries(
            &dir.join("processed-sessions.txt.render"),
            &HashMap::from([("sess-1".to_string(), Utc::now())]),
        )
        .unwrap();
        clear_processed(&dir);

        let r2 = run_review(&readers, &tracker, &ledger_args(&dir, "2026-10-13", true)).unwrap();
        assert_eq!(r2.sessions_scanned, 1);
        assert_eq!(r2.corrections.len(), 0);
        assert!(
            fs::read_to_string(dir.join("processed-sessions.txt.render")).unwrap().trim().is_empty(),
            "stale render entry must resolve"
        );
        assert!(fs::read_to_string(dir.join("processed-sessions.txt")).unwrap().contains("sess-1"));
        let r3 = run_review(&readers, &tracker, &ledger_args(&dir, "2026-10-13", true)).unwrap();
        assert_eq!(r3.sessions_scanned, 0, "nothing re-queued");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn window_total_follows_session_modified_time() {
        // roborev 1541: a 24-hour nightly window must not count the
        // previous night's signals from sessions last modified before it.
        let dir = test_dir("ledger-window-nightly");
        let now = Utc::now();
        let readers: Vec<Box<dyn Reader>> = vec![
            Box::new(SinceAwareReader {
                session_id: "sess-old".into(),
                modified: now - chrono::Duration::hours(30),
                messages: multi_correction_messages(&[C1]),
            }),
            Box::new(SinceAwareReader {
                session_id: "sess-recent".into(),
                modified: now - chrono::Duration::hours(2),
                messages: multi_correction_messages(&[C2]),
            }),
        ];
        let tracker = CountingTracker::new(&[]);
        let mut a1 = ledger_args(&dir, "2026-10-12", true);
        a1.since = now - chrono::Duration::hours(48);
        let r1 = run_review(&readers, &tracker, &a1).unwrap();
        assert_eq!(r1.corrections.len(), 2);
        assert_eq!(r1.in_window.as_ref().unwrap().corrections, 2);

        // The next night, a 24-hour window, both sessions already processed.
        let mut a2 = ledger_args(&dir, "2026-10-13", true);
        a2.since = now - chrono::Duration::hours(24);
        let r2 = run_review(&readers, &tracker, &a2).unwrap();
        assert_eq!(r2.sessions_scanned, 0);
        assert_eq!(
            r2.in_window.as_ref().unwrap().corrections,
            1,
            "only the session modified inside the window counts"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dry_run_does_not_write_ledger() {
        let dir = test_dir("ledger-dry-run");
        let mut args = ledger_args(&dir, "2026-10-12", true);
        args.dry_run = true;
        let r = run_review(&fixture("sess-1", &[C1]), &CountingTracker::new(&[]), &args).unwrap();
        assert_eq!(r.corrections.len(), 1);
        assert!(!dir.join("processed-sessions.txt.signals").exists());
        assert!(!dir.join("processed-sessions.txt.render").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_processed_file_means_no_ledger() {
        let dir = test_dir("ledger-none");
        let mut args = ledger_args(&dir, "2026-10-12", false);
        args.processed_file = None;
        let readers = fixture("sess-1", &[C1]);
        let r1 = run_review(&readers, &CountingTracker::new(&[]), &args).unwrap();
        assert!(r1.detected.is_none());
        let body = digest_for(&dir, "2026-10-12");
        assert!(!body.contains("_detected:"), "{body}");
        args.date = NaiveDate::from_ymd_opt(2026, 10, 13).unwrap();
        let r2 = run_review(&readers, &CountingTracker::new(&[]), &args).unwrap();
        assert_eq!(r2.corrections.len(), 1, "without a ledger every scan counts, as before");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn p0_counts_seen_errors() {
        let dir = test_dir("ledger-p0");
        let failing = |s: &str| -> Box<dyn Reader> {
            Box::new(FixtureReader {
                agent: None,
                machine: None,
                dedupe_key: None,
                session_id: s.into(),
                messages: vec![Message {
                    role: Some("tool".into()),
                    content: Some(serde_json::Value::String(
                        r#"{"success": false, "error": "boom"}"#.into(),
                    )),
                    name: Some("web_fetch".into()),
                }],
                stats: None,
                persona: None,
                channel: None,
            })
        };
        let tracker = CountingTracker::new(&[]);
        let readers1: Vec<Box<dyn Reader>> = vec![failing("s1"), failing("s2")];
        let r1 = run_review(&readers1, &tracker, &ledger_args(&dir, "2026-10-12", false)).unwrap();
        assert!(r1.p0_alerts.is_empty());
        // Next night s1 and s2 are rescanned (seen errors) and s3 is new.
        clear_processed(&dir);
        let readers2: Vec<Box<dyn Reader>> = vec![failing("s1"), failing("s2"), failing("s3")];
        let r2 = run_review(&readers2, &tracker, &ledger_args(&dir, "2026-10-13", false)).unwrap();
        assert_eq!(r2.errors.len(), 1, "only s3's error is new");
        assert!(r2.p0_alerts.contains_key("web_fetch"), "P0 counts seen errors");
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- grown sessions (jibot-code#w3x1) ----

    /// One session whose transcript and modified time a test sets per run,
    /// as a Claude Code session file grows between two nightlies.
    struct GrowingReader {
        session_id: String,
        key: Option<String>,
        modified: DateTime<Utc>,
        messages: Vec<Message>,
        stats: Option<SessionStats>,
    }

    impl Reader for GrowingReader {
        fn name(&self) -> &str {
            "growing"
        }
        fn dedupe_key(&self, handle: &TranscriptHandle) -> String {
            self.key.clone().unwrap_or_else(|| handle.session_id.clone())
        }
        fn discover(&self, _since: DateTime<Utc>) -> Result<Vec<TranscriptHandle>, JilogReviewError> {
            Ok(vec![TranscriptHandle {
                session_id: self.session_id.clone(),
                path: PathBuf::from("/nonexistent/growing.jsonl"),
                modified: self.modified,
                reader_name: "growing".to_string(),
                persona: None,
                channel: None,
            }])
        }
        fn load(&self, _handle: &TranscriptHandle) -> Result<Vec<Message>, JilogReviewError> {
            Ok(self.messages.clone())
        }
        fn load_stats(&self, _handle: &TranscriptHandle) -> Result<Option<SessionStats>, JilogReviewError> {
            Ok(self.stats.clone())
        }
    }

    fn growing(session: &str, modified: DateTime<Utc>, messages: Vec<Message>) -> Vec<Box<dyn Reader>> {
        vec![Box::new(GrowingReader {
            session_id: session.into(),
            key: None,
            modified,
            messages,
            stats: None,
        })]
    }

    fn web_fetch_failure() -> Message {
        Message {
            role: Some("tool".into()),
            content: Some(serde_json::Value::String(r#"{"success": false, "error": "boom"}"#.into())),
            name: Some("web_fetch".into()),
        }
    }

    #[test]
    fn grown_session_is_rescanned_and_only_the_new_correction_counts() {
        let dir = test_dir("grown-rescan");
        let tracker = CountingTracker::new(&[]);
        let t1 = Utc::now() - chrono::Duration::hours(3);
        let t2 = Utc::now() - chrono::Duration::hours(1);

        let r1 = run_review(
            &growing("long", t1, multi_correction_messages(&[C1])),
            &tracker,
            &ledger_args(&dir, "2026-12-05", true),
        )
        .unwrap();
        assert_eq!(r1.corrections.len(), 1);
        let scanned = fs::read_to_string(dir.join("processed-sessions.txt.scanned")).unwrap();
        assert!(scanned.contains("\tlong\n"), "{scanned}");

        // Unchanged transcript: skipped, as before.
        let same = run_review(
            &growing("long", t1, multi_correction_messages(&[C1])),
            &tracker,
            &ledger_args(&dir, "2026-12-06", true),
        )
        .unwrap();
        assert_eq!(same.sessions_scanned, 0);

        // The user typed a correction after the first nightly.
        let r2 = run_review(
            &growing("long", t2, multi_correction_messages(&[C1, C2])),
            &tracker,
            &ledger_args(&dir, "2026-12-07", true),
        )
        .unwrap();
        assert_eq!(r2.sessions_scanned, 1);
        let contexts: Vec<&str> = r2.corrections.iter().map(|c| c.context.as_str()).collect();
        assert_eq!(contexts, vec![C2], "the new turn is read, the old one not recounted");
        assert_eq!(tracker.creates(), vec![C1.to_string(), C2.to_string()], "each filed once");
        assert!(digest_for(&dir, "2026-12-07").contains("\ncorrections: 1\n"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn processed_session_without_a_watermark_gets_one_without_a_replay() {
        // A processed file written before `.scanned` existed: the session
        // is not replayed, but its growth from here on is read.
        let dir = test_dir("grown-legacy");
        let tracker = CountingTracker::new(&[]);
        let t1 = Utc::now() - chrono::Duration::hours(5);
        let t2 = Utc::now() - chrono::Duration::hours(3);
        let t3 = Utc::now() - chrono::Duration::hours(1);
        run_review(
            &growing("old", t1, multi_correction_messages(&[C1])),
            &tracker,
            &ledger_args(&dir, "2026-12-05", false),
        )
        .unwrap();
        fs::remove_file(dir.join("processed-sessions.txt.scanned")).unwrap();

        let r2 = run_review(
            &growing("old", t2, multi_correction_messages(&[C1, C2])),
            &tracker,
            &ledger_args(&dir, "2026-12-06", false),
        )
        .unwrap();
        assert_eq!(r2.sessions_scanned, 0, "no replay of turns from before the upgrade");
        let scanned = fs::read_to_string(dir.join("processed-sessions.txt.scanned")).unwrap();
        assert!(scanned.contains("\told\n"), "{scanned}");

        const C3: &str = "that's not the file I meant";
        let r3 = run_review(
            &growing("old", t3, multi_correction_messages(&[C1, C2, C3])),
            &tracker,
            &ledger_args(&dir, "2026-12-07", false),
        )
        .unwrap();
        assert_eq!(r3.sessions_scanned, 1);
        let contexts: Vec<&str> = r3.corrections.iter().map(|c| c.context.as_str()).collect();
        assert_eq!(contexts, vec![C3], "C2 is history, recorded at the baseline");
        assert_eq!(tracker.creates().len(), 0, "creates were off; the baseline filed nothing");
        assert_eq!(r3.in_window.as_ref().unwrap().corrections, 2, "C1 and C3, not the baseline's C2");
        // The rescan detects all three; C1 and the baseline's C2 were
        // counted before, and the header says so (jibot-code#24jm).
        let body = digest_for(&dir, "2026-12-07");
        assert!(body.contains("\ncorrections_detected: 3\n"), "{body}");
        assert!(body.contains("\ncorrections_already_counted: 2\n"), "{body}");
        assert!(body.contains("\ncorrections: 1\n"), "{body}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rescan_does_not_count_spend_twice() {
        let dir = test_dir("grown-spend");
        let tracker = CountingTracker::new(&[]);
        let stats = SessionStats {
            cost_usd: Some("1.50".into()),
            input_tokens: 100,
            output_tokens: 10,
            ..Default::default()
        };
        let reader = |modified, contexts: &[&str]| -> Vec<Box<dyn Reader>> {
            vec![Box::new(GrowingReader {
                session_id: "paid".into(),
                key: None,
                modified,
                messages: multi_correction_messages(contexts),
                stats: Some(stats.clone()),
            })]
        };
        let r1 = run_review(
            &reader(Utc::now() - chrono::Duration::hours(3), &[C1]),
            &tracker,
            &ledger_args(&dir, "2026-12-05", false),
        )
        .unwrap();
        assert_eq!(r1.spend.as_ref().unwrap().sessions_with_stats, 1);
        let r2 = run_review(
            &reader(Utc::now() - chrono::Duration::hours(1), &[C1, C2]),
            &tracker,
            &ledger_args(&dir, "2026-12-06", false),
        )
        .unwrap();
        assert_eq!(r2.corrections.len(), 1);
        assert!(r2.spend.is_none(), "the first scan counted this session's spend");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rescan_does_not_feed_counted_errors_to_p0() {
        let dir = test_dir("grown-p0");
        let tracker = CountingTracker::new(&[]);
        let t1 = Utc::now() - chrono::Duration::hours(3);
        let t2 = Utc::now() - chrono::Duration::hours(1);
        let sessions = |modified, extra: &[&str]| -> Vec<Box<dyn Reader>> {
            ["a", "b", "c"]
                .iter()
                .map(|s| -> Box<dyn Reader> {
                    let mut messages = vec![web_fetch_failure()];
                    messages.extend(multi_correction_messages(extra));
                    Box::new(GrowingReader {
                        session_id: (*s).into(),
                        key: None,
                        modified,
                        messages,
                        stats: None,
                    })
                })
                .collect()
        };
        let r1 = run_review(&sessions(t1, &[]), &tracker, &ledger_args(&dir, "2026-12-05", false)).unwrap();
        assert!(r1.p0_alerts.contains_key("web_fetch"));
        // All three grow, with no new failure: no P0 from the old errors.
        let r2 = run_review(&sessions(t2, &[C1]), &tracker, &ledger_args(&dir, "2026-12-06", false)).unwrap();
        assert_eq!(r2.sessions_scanned, 3);
        assert_eq!(r2.corrections.len(), 3);
        assert!(r2.p0_alerts.is_empty(), "{:?}", r2.p0_alerts);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_watermarks_never_expire() {
        let now = Utc::now();
        let old = now - chrono::Duration::days(400);
        let before: HashMap<String, DateTime<Utc>> = [("months-old".to_string(), old)].into_iter().collect();
        let scanned: HashMap<String, DateTime<Utc>> = [("u1".to_string(), now)].into_iter().collect();
        let next = next_scan_watermarks(&before, &scanned);
        assert_eq!(next.get("u1"), Some(&now));
        assert_eq!(next.get("months-old"), Some(&old), "a resumed old session must be rescanned, not baselined");

        let path = test_dir("watermark-state").join("scanned");
        let _ = fs::create_dir_all(path.parent().unwrap());
        RetrySessions::save_entries(&path, &next).unwrap();
        let wm = RetrySessions::load(&path).unwrap();
        assert_eq!(scan_state(&wm, "u1", now), ScanState::Unchanged);
        assert_eq!(scan_state(&wm, "u1", now + chrono::Duration::seconds(1)), ScanState::Grown);
        assert_eq!(scan_state(&wm, "months-old", now), ScanState::Grown);
        assert_eq!(scan_state(&wm, "never-seen", now), ScanState::NoWatermark);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn same_date_rerun_of_grown_sessions_keeps_the_digest() {
        let dir = test_dir("grown-same-date");
        let tracker = CountingTracker::new(&[]);
        let t1 = Utc::now() - chrono::Duration::hours(3);
        let t2 = Utc::now() - chrono::Duration::hours(2);
        let t3 = Utc::now() - chrono::Duration::hours(1);
        run_review(&growing("s", t1, multi_correction_messages(&[C1])), &tracker, &ledger_args(&dir, "2026-12-07", false))
            .unwrap();
        // Same date, the session grew by an ordinary reply: C1 stays rendered.
        let mut longer = multi_correction_messages(&[C1]);
        longer.push(Message { role: Some("assistant".into()), content: Some(serde_json::json!("more")), name: None });
        run_review(&growing("s", t2, longer), &tracker, &ledger_args(&dir, "2026-12-07", false)).unwrap();
        assert!(digest_for(&dir, "2026-12-07").contains(C1), "the earlier digest is kept");

        // Same date again, with a new correction: kept for the next digest.
        run_review(&growing("s", t3, multi_correction_messages(&[C1, C2])), &tracker, &ledger_args(&dir, "2026-12-07", false))
            .unwrap();
        assert!(digest_for(&dir, "2026-12-07").contains(C1));
        let next = run_review(
            &growing("s", t3, multi_correction_messages(&[C1, C2])),
            &tracker,
            &ledger_args(&dir, "2026-12-08", false),
        )
        .unwrap();
        let contexts: Vec<&str> = next.corrections.iter().map(|c| c.context.as_str()).collect();
        assert_eq!(contexts, vec![C2], "the new correction reaches the next digest");
        assert_eq!(next.sessions_scanned, 1, "brought back by `.render` though unchanged");
        let processed = fs::read_to_string(dir.join("processed-sessions.txt")).unwrap();
        assert!(processed.lines().any(|l| l == "s"), "a deferred rescan stays processed");
        let ledger = fs::read_to_string(dir.join("processed-sessions.txt.signals")).unwrap();
        let t1_stamp = t1.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
        assert!(ledger.lines().any(|l| l.contains(&t1_stamp)), "C1 keeps its time: {ledger}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_another_reader_processed_is_not_rescanned_under_its_id() {
        // Raw rollout first, then the archive copy of the same session with a
        // later modified time (an archive's live session reports now).
        let dir = test_dir("grown-cross-reader");
        let tracker = CountingTracker::new(&[]);
        let t1 = Utc::now() - chrono::Duration::hours(3);
        let readers = |archive_modified| -> Vec<Box<dyn Reader>> {
            vec![
                Box::new(GrowingReader {
                    session_id: "rollout-2026-u1".into(),
                    key: Some("u1".into()),
                    modified: t1,
                    messages: multi_correction_messages(&[C1]),
                    stats: None,
                }),
                Box::new(GrowingReader {
                    session_id: "codex:u1".into(),
                    key: Some("u1".into()),
                    modified: archive_modified,
                    messages: multi_correction_messages(&[C1]),
                    stats: None,
                }),
            ]
        };
        let r1 = run_review(&readers(t1), &tracker, &ledger_args(&dir, "2026-12-06", false)).unwrap();
        assert_eq!(r1.corrections.len(), 1);
        let r2 = run_review(&readers(Utc::now()), &tracker, &ledger_args(&dir, "2026-12-07", false)).unwrap();
        assert_eq!(r2.sessions_scanned, 0, "{:?}", r2.corrections);
        assert!(r2.corrections.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn filing_a_signal_counted_before_its_session_grew_keeps_its_time() {
        let dir = test_dir("grown-file-later");
        let tracker = CountingTracker::new(&[]);
        let t1 = Utc::now() - chrono::Duration::hours(3);
        let t2 = Utc::now() - chrono::Duration::hours(1);
        run_review(&growing("s", t1, multi_correction_messages(&[C1])), &tracker, &ledger_args(&dir, "2026-12-06", false))
            .unwrap();
        run_review(&growing("s", t2, multi_correction_messages(&[C1, C2])), &tracker, &ledger_args(&dir, "2026-12-07", true))
            .unwrap();
        assert_eq!(tracker.creates(), vec![C1.to_string(), C2.to_string()]);
        let ledger = fs::read_to_string(dir.join("processed-sessions.txt.signals")).unwrap();
        let stamp = |t: DateTime<Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
        assert_eq!(ledger.lines().filter(|l| l.contains(&format!("\tcf\t{}\t", stamp(t1)))).count(), 1, "{ledger}");
        assert_eq!(ledger.lines().filter(|l| l.contains(&format!("\tcf\t{}\t", stamp(t2)))).count(), 1, "{ledger}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_review_reports_the_classifier_alarm_in_every_mode() {
        // jibot-code#chk5: the alarm is on the report, dry run included,
        // and in the written digest's p0_count.
        let dir = test_dir("classifier-alarm");
        let readers: Vec<Box<dyn Reader>> = (0..20)
            .map(|i| -> Box<dyn Reader> {
                Box::new(FixtureReader {
                    agent: None,
                    machine: None,
                    dedupe_key: None,
                    session_id: format!("s{i}"),
                    messages: vec![Message {
                        role: Some("assistant".into()),
                        content: Some(serde_json::Value::String(
                            "I hardcoded the path for now.".into(),
                        )),
                        name: None,
                    }],
                    stats: None,
                    persona: None,
                    channel: None,
                })
            })
            .collect();
        let tracker = CountingTracker::new(&[]);
        let mut args = ledger_args(&dir, "2026-11-20", false);
        args.dry_run = true;
        let dry = run_review(&readers, &tracker, &args).unwrap();
        assert!(dry.classifier_degenerate.as_deref().is_some_and(|m| m.contains("20 of 20")));
        args.dry_run = false;
        let wet = run_review(&readers, &tracker, &args).unwrap();
        assert!(wet.classifier_degenerate.is_some());
        let body = digest_for(&dir, "2026-11-20");
        assert!(body.contains("p0_count: 1\n"), "{body}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_digest_detected_header() {
        let detected = LedgerCounts {
            detected: KindCounts { corrections: 5, errors: 4, workarounds: 3, deferrals: 2, patterns: 1 },
            in_window: KindCounts { corrections: 9, errors: 8, workarounds: 7, deferrals: 6, patterns: 0 },
            already_counted: KindCounts { corrections: 4, errors: 3, workarounds: 2, deferrals: 1, patterns: 0 },
        };
        let personas = BTreeMap::from([(
            "jibot@ops".to_string(),
            PersonaCounts { persona: "jibot".into(), channel: Some("ops".into()), sessions: 1, ..Default::default() },
        )]);
        let with = render_digest_full(
            "2026-10-13", &[], &[], &[], &[], &[], &HashMap::new(), None, None,
            &HashMap::new(), &no_issues(), &personas, Some(&detected), None,
        );
        for line in [
            "\nsignals_detected: 15\n",
            "\ncorrections_detected: 5\n",
            "\nerrors_detected: 4\n",
            "\nworkarounds_detected: 3\n",
            "\ndeferrals_detected: 2\n",
            "\npatterns_detected: 1\n",
            "\nsignals_in_window: 30\n",
            "\ncorrections_in_window: 9\n",
            "\nerrors_in_window: 8\n",
            "\nworkarounds_in_window: 7\n",
            "\ndeferrals_in_window: 6\n",
            "\npatterns_in_window: 0\n",
            "\nsignals_already_counted: 10\n",
            "\ncorrections_already_counted: 4\n",
            "\nerrors_already_counted: 3\n",
            "\nworkarounds_already_counted: 2\n",
            "\ndeferrals_already_counted: 1\n",
            "\npatterns_already_counted: 0\n",
            "\n## Personas (detected)\n",
        ] {
            assert!(with.contains(line), "missing {line:?} in:\n{with}");
        }
        let without = render_digest(
            "2026-10-13", &[], &[], &[], &[], &[], &HashMap::new(), None, None,
            &HashMap::new(), &no_issues(), &personas,
        );
        assert!(!without.contains("_detected:"));
        assert!(!without.contains("_in_window:"));
        assert!(!without.contains("_already_counted:"));
        assert!(without.contains("\n## Personas\n"));
    }
}
