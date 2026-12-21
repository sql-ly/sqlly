//! Schedule staggering and capacity smoothing optimizer for Microsoft Fabric.
//!
//! Analyzes scheduled item concurrency and estimated CU weight across 60-minute
//! hourly or 1440-minute daily slots, then runs a deterministic greedy
//! capacity-smoothing optimizer that shifts unpinned jobs by minimal minute
//! offsets (preserving each job's cadence) to minimize peak concurrency and
//! bursting pressure.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Timelike, Utc};
use serde::{Deserialize, Serialize};

use crate::export::{csv_field, md_cell};
use crate::hotspots::HotspotInput;
use crate::model::{Inventory, ItemType};
use crate::schedules::{ItemSchedule, ScheduleConfig};

/// Time horizon used to build the slot concurrency histogram.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SlotHorizon {
    /// 60 one-minute slots representing minute-of-the-hour (`0..60`).
    Hourly60,
    /// 1440 one-minute slots representing minute-of-the-day (`0..1440`).
    Daily1440,
}

impl SlotHorizon {
    pub fn num_slots(self) -> u16 {
        match self {
            Self::Hourly60 => 60,
            Self::Daily1440 => 1440,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Hourly60 => "60-minute (hourly)",
            Self::Daily1440 => "1440-minute (daily)",
        }
    }
}

/// Input description of one scheduled Fabric item.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScheduledJobInput {
    pub workspace: String,
    pub item_name: String,
    pub item_type: String,
    /// Current start minutes within the horizon (`0..60` for hourly, `0..1440` for daily).
    pub current_minutes: Vec<u16>,
    /// Relative CU weight used to break concurrency ties and smooth compute peaks.
    pub estimated_cu_weight: f64,
    /// Recurrence interval in minutes (e.g. `60` for hourly, `1440` for daily).
    pub frequency_minutes: u16,
    /// Pinned jobs are never shifted by the optimizer.
    pub pinned: bool,
}

/// Concurrency and CU load recorded for a single minute slot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SlotLoad {
    pub slot_minute: u16,
    pub job_count: usize,
    pub total_cu_weight: f64,
    pub jobs: Vec<String>,
}

/// Proposed stagger adjustment for a single scheduled job.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StaggerProposal {
    pub workspace: String,
    pub item_name: String,
    pub item_type: String,
    pub pinned: bool,
    pub estimated_cu_weight: f64,
    pub frequency_minutes: u16,
    pub old_minutes: Vec<u16>,
    pub proposed_minutes: Vec<u16>,
    pub offset_minutes: i32,
    pub suggested_cron: String,
    pub reason: String,
}

/// Complete before/after capacity smoothing plan.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StaggerPlan {
    pub horizon: SlotHorizon,
    pub proposals: Vec<StaggerProposal>,
    pub peak_concurrency_before: usize,
    pub peak_concurrency_after: usize,
    pub peak_cu_before: f64,
    pub peak_cu_after: f64,
    pub colliding_slots_before: usize,
    pub colliding_slots_after: usize,
    pub peak_reduction_pct: f64,
    pub cu_peak_reduction_pct: f64,
    pub before_histogram: Vec<SlotLoad>,
    pub after_histogram: Vec<SlotLoad>,
}

/// Default relative CU weight heuristic by Fabric item type.
pub fn default_cu_weight(item_type: &ItemType) -> f64 {
    match item_type {
        ItemType::Notebook | ItemType::SparkJobDefinition => 5.0,
        ItemType::SemanticModel => 4.0,
        ItemType::Dataflow => 3.5,
        ItemType::DataPipeline => 3.0,
        ItemType::CopyJob => 2.0,
        _ => 2.0,
    }
}

/// Convert [`ItemSchedule`] entries and [`Inventory`] metadata into
/// [`ScheduledJobInput`] records ready for [`optimize_schedules`].
pub fn scheduled_jobs_from_schedules(
    inventory: &Inventory,
    schedules: &[ItemSchedule],
    _now: DateTime<Utc>,
) -> Vec<ScheduledJobInput> {
    let mut jobs = Vec::new();
    for sched in schedules {
        if !sched.enabled {
            continue;
        }
        let workspace = inventory
            .workspace(&sched.item.workspace_id)
            .map(|w| w.display_name.clone())
            .unwrap_or_else(|| sched.item.workspace_id.clone());
        let item = inventory.item(&sched.item);
        let item_name = item
            .map(|i| i.display_name.clone())
            .unwrap_or_else(|| sched.item.item_id.clone());
        let (item_type_str, cu_weight) = match item {
            Some(it) => (
                it.item_type.api_name().to_string(),
                default_cu_weight(&it.item_type),
            ),
            None => (sched.job_type.clone(), 2.0),
        };

        let (current_minutes, frequency_minutes) = match &sched.config {
            ScheduleConfig::Interval { minutes } => {
                let freq = (*minutes).clamp(1, 1440) as u16;
                let anchor = sched
                    .start
                    .map(|dt| (dt.hour() * 60 + dt.minute()) as u16)
                    .unwrap_or(0);
                (vec![anchor % freq.max(1)], freq)
            }
            ScheduleConfig::Daily { times }
            | ScheduleConfig::Weekly { times, .. }
            | ScheduleConfig::Monthly { times, .. } => {
                let mut mins: Vec<u16> = times
                    .iter()
                    .map(|t| (t.hour() * 60 + t.minute()) as u16)
                    .collect();
                mins.sort_unstable();
                mins.dedup();
                if mins.is_empty() {
                    continue;
                }
                (mins, 1440)
            }
            ScheduleConfig::Other { .. } => continue,
        };

        jobs.push(ScheduledJobInput {
            workspace,
            item_name,
            item_type: item_type_str,
            current_minutes,
            estimated_cu_weight: cu_weight,
            frequency_minutes,
            pinned: false,
        });
    }
    jobs
}

/// Convenience converter from [`HotspotInput`] directly into [`ScheduledJobInput`].
pub fn scheduled_jobs_from_hotspot_input(input: &HotspotInput<'_>) -> Vec<ScheduledJobInput> {
    scheduled_jobs_from_schedules(input.inventory, input.schedules, input.now)
}

/// Optimize scheduled jobs using an automatically selected horizon
/// (`Hourly60` when all jobs have `frequency_minutes <= 60` and minutes `< 60`,
/// otherwise `Daily1440`).
pub fn optimize_schedules(jobs: &[ScheduledJobInput]) -> StaggerPlan {
    let hourly = !jobs.is_empty()
        && jobs.iter().all(|j| {
            j.frequency_minutes > 0
                && j.frequency_minutes <= 60
                && j.current_minutes.iter().all(|&m| m < 60)
        });
    let horizon = if hourly {
        SlotHorizon::Hourly60
    } else {
        SlotHorizon::Daily1440
    };
    optimize_schedules_with_horizon(jobs, horizon)
}

/// Optimize scheduled jobs over an explicit [`SlotHorizon`].
pub fn optimize_schedules_with_horizon(
    jobs: &[ScheduledJobInput],
    horizon: SlotHorizon,
) -> StaggerPlan {
    let num_slots = horizon.num_slots();
    let before_slots: Vec<Vec<u16>> = jobs
        .iter()
        .map(|j| expand_job_slots(j, 0, num_slots))
        .collect();
    let before_histogram = build_histogram(jobs, &before_slots);
    let (peak_concurrency_before, peak_cu_before, colliding_slots_before) =
        histogram_stats(&before_histogram);

    // Deterministic placement order: pinned jobs first, then unpinned ordered by
    // highest CU weight, most frequent firings, and (workspace, item_name).
    let mut order: Vec<usize> = (0..jobs.len()).collect();
    order.sort_by(|&a, &b| {
        jobs[b]
            .pinned
            .cmp(&jobs[a].pinned)
            .then_with(|| {
                jobs[b]
                    .estimated_cu_weight
                    .total_cmp(&jobs[a].estimated_cu_weight)
            })
            .then_with(|| before_slots[b].len().cmp(&before_slots[a].len()))
            .then_with(|| jobs[a].workspace.cmp(&jobs[b].workspace))
            .then_with(|| jobs[a].item_name.cmp(&jobs[b].item_name))
    });

    let mut slot_counts = vec![0usize; num_slots as usize];
    let mut slot_cu = vec![0.0f64; num_slots as usize];
    let mut chosen_offsets = vec![0i32; jobs.len()];
    let mut placed_slots: Vec<Vec<u16>> = vec![Vec::new(); jobs.len()];

    for &idx in &order {
        let job = &jobs[idx];
        let weight = job.estimated_cu_weight.max(0.0);
        if job.pinned {
            let slots = expand_job_slots(job, 0, num_slots);
            add_load(&mut slot_counts, &mut slot_cu, &slots, weight);
            chosen_offsets[idx] = 0;
            placed_slots[idx] = slots;
            continue;
        }

        let best_offset = find_best_offset(job, num_slots, &slot_counts, &slot_cu);
        let slots = expand_job_slots(job, best_offset, num_slots);
        add_load(&mut slot_counts, &mut slot_cu, &slots, weight);
        chosen_offsets[idx] = best_offset;
        placed_slots[idx] = slots;
    }

    // Deterministic refinement pass: if any unpinned job sits on the global peak
    // slot and another offset strictly lowers global (peak_concurrency, peak_cu), move it.
    for _ in 0..2 {
        let mut improved = false;
        for &idx in &order {
            let job = &jobs[idx];
            if job.pinned {
                continue;
            }
            let weight = job.estimated_cu_weight.max(0.0);
            let cur_peak_c = slot_counts.iter().copied().max().unwrap_or(0);
            let cur_peak_cu = slot_cu.iter().copied().fold(0.0f64, f64::max);
            let on_peak = placed_slots[idx]
                .iter()
                .any(|&s| slot_counts[s as usize] == cur_peak_c);
            if !on_peak {
                continue;
            }

            sub_load(&mut slot_counts, &mut slot_cu, &placed_slots[idx], weight);
            let candidate = find_best_offset(job, num_slots, &slot_counts, &slot_cu);
            let cand_slots = expand_job_slots(job, candidate, num_slots);
            add_load(&mut slot_counts, &mut slot_cu, &cand_slots, weight);

            let new_peak_c = slot_counts.iter().copied().max().unwrap_or(0);
            let new_peak_cu = slot_cu.iter().copied().fold(0.0f64, f64::max);
            if new_peak_c < cur_peak_c
                || (new_peak_c == cur_peak_c && new_peak_cu + 1e-6 < cur_peak_cu)
            {
                chosen_offsets[idx] = candidate;
                placed_slots[idx] = cand_slots;
                improved = true;
            } else {
                // Revert to previous placement.
                sub_load(&mut slot_counts, &mut slot_cu, &cand_slots, weight);
                add_load(&mut slot_counts, &mut slot_cu, &placed_slots[idx], weight);
            }
        }
        if !improved {
            break;
        }
    }

    let after_histogram = build_histogram(jobs, &placed_slots);
    let (peak_concurrency_after, peak_cu_after, colliding_slots_after) =
        histogram_stats(&after_histogram);

    let peak_reduction_pct = if peak_concurrency_before == 0 {
        0.0
    } else {
        let diff = peak_concurrency_before.saturating_sub(peak_concurrency_after);
        round2((diff as f64 / peak_concurrency_before as f64) * 100.0)
    };
    let cu_peak_reduction_pct = if peak_cu_before <= 0.0 {
        0.0
    } else {
        let diff = (peak_cu_before - peak_cu_after).max(0.0);
        round2((diff / peak_cu_before) * 100.0)
    };

    // Build proposals in original job order.
    let before_map: BTreeMap<u16, usize> = before_histogram
        .iter()
        .map(|s| (s.slot_minute, s.job_count))
        .collect();

    let proposals = jobs
        .iter()
        .enumerate()
        .map(|(i, job)| {
            let offset = chosen_offsets[i];
            let old_minutes = normalize_minutes(&job.current_minutes, num_slots);
            let proposed_minutes = shift_minutes(&old_minutes, offset, num_slots);
            let suggested_cron = format_cron(&proposed_minutes, job.frequency_minutes, horizon);
            let max_before_slot = before_slots[i]
                .iter()
                .filter_map(|s| before_map.get(s).copied())
                .max()
                .unwrap_or(1);

            let reason = if job.pinned {
                format!(
                    "Pinned schedule — kept at {}.",
                    format_minute_list(&old_minutes, horizon)
                )
            } else if offset == 0 {
                if max_before_slot > 1 {
                    format!(
                        "Anchor job kept at {} while {} colliding job(s) stagger away.",
                        format_minute_list(&old_minutes, horizon),
                        max_before_slot - 1
                    )
                } else {
                    format!(
                        "No collision — kept at {}.",
                        format_minute_list(&old_minutes, horizon)
                    )
                }
            } else {
                let sign = if offset > 0 { "+" } else { "" };
                format!(
                    "Shifted {sign}{offset}m from {} to {} to relieve {}-job collision.",
                    format_minute_list(&old_minutes, horizon),
                    format_minute_list(&proposed_minutes, horizon),
                    max_before_slot
                )
            };

            StaggerProposal {
                workspace: job.workspace.clone(),
                item_name: job.item_name.clone(),
                item_type: job.item_type.clone(),
                pinned: job.pinned,
                estimated_cu_weight: job.estimated_cu_weight,
                frequency_minutes: job.frequency_minutes,
                old_minutes,
                proposed_minutes,
                offset_minutes: offset,
                suggested_cron,
                reason,
            }
        })
        .collect();

    StaggerPlan {
        horizon,
        proposals,
        peak_concurrency_before,
        peak_concurrency_after,
        peak_cu_before: round2(peak_cu_before),
        peak_cu_after: round2(peak_cu_after),
        colliding_slots_before,
        colliding_slots_after,
        peak_reduction_pct,
        cu_peak_reduction_pct,
        before_histogram,
        after_histogram,
    }
}

fn effective_search_period(job: &ScheduledJobInput, num_slots: u16) -> u16 {
    if job.frequency_minutes > 0 && job.frequency_minutes < num_slots {
        job.frequency_minutes
    } else {
        num_slots
    }
}

fn candidate_offsets(period: u16) -> Vec<i32> {
    let half = (period / 2) as i32;
    let mut offsets = Vec::with_capacity(period as usize);
    offsets.push(0);
    // Prefer clean 5-minute stagger boundaries first when available, then every minute.
    let mut seen = BTreeSet::new();
    seen.insert(0i32);
    let mut step = 5i32;
    while step <= half {
        if seen.insert(step) {
            offsets.push(step);
        }
        if step < half && seen.insert(-step) {
            offsets.push(-step);
        }
        step += 5;
    }
    for d in 1..=half {
        if seen.insert(d) {
            offsets.push(d);
        }
        if seen.insert(-d) {
            offsets.push(-d);
        }
    }
    offsets
}

fn find_best_offset(
    job: &ScheduledJobInput,
    num_slots: u16,
    slot_counts: &[usize],
    slot_cu: &[f64],
) -> i32 {
    let period = effective_search_period(job, num_slots);
    let weight = job.estimated_cu_weight.max(0.0);
    let mut best_offset = 0i32;
    let mut best_score: Option<(usize, u64, usize, i32, u8)> = None;

    for offset in candidate_offsets(period) {
        let slots = expand_job_slots(job, offset, num_slots);
        let mut max_c = 0usize;
        let mut max_cu = 0.0f64;
        let mut total_overlap = 0usize;
        for &s in &slots {
            let c = slot_counts[s as usize] + 1;
            let cu = slot_cu[s as usize] + weight;
            if c > max_c {
                max_c = c;
            }
            if cu > max_cu {
                max_cu = cu;
            }
            total_overlap += slot_counts[s as usize];
        }
        let max_cu_milli = (max_cu * 1000.0).round() as u64;
        let neg_tiebreak = if offset >= 0 { 0u8 } else { 1u8 };
        let score = (
            max_c,
            max_cu_milli,
            total_overlap,
            offset.abs(),
            neg_tiebreak,
        );
        if best_score.is_none_or(|b| score < b) {
            best_score = Some(score);
            best_offset = offset;
            // Short-circuit if zero-offset already has zero collisions.
            if offset == 0 && max_c <= 1 && total_overlap == 0 {
                break;
            }
        }
    }

    best_offset
}

fn normalize_minutes(minutes: &[u16], num_slots: u16) -> Vec<u16> {
    let mut out: Vec<u16> = minutes.iter().map(|&m| m % num_slots).collect();
    if out.is_empty() {
        out.push(0);
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn shift_minutes(minutes: &[u16], offset: i32, num_slots: u16) -> Vec<u16> {
    let n = num_slots as i32;
    let mut out: Vec<u16> = minutes
        .iter()
        .map(|&m| (m as i32 + offset).rem_euclid(n) as u16)
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

fn expand_job_slots(job: &ScheduledJobInput, offset: i32, num_slots: u16) -> Vec<u16> {
    let base = normalize_minutes(&job.current_minutes, num_slots);
    let shifted = shift_minutes(&base, offset, num_slots);
    let mut slots = BTreeSet::new();
    let freq = job.frequency_minutes;
    if freq > 0 && freq < num_slots {
        for start in shifted {
            let mut m = start % freq;
            while m < num_slots {
                slots.insert(m);
                match m.checked_add(freq) {
                    Some(next) => m = next,
                    None => break,
                }
            }
        }
    } else {
        for m in shifted {
            slots.insert(m);
        }
    }
    slots.into_iter().collect()
}

fn add_load(counts: &mut [usize], cu: &mut [f64], slots: &[u16], weight: f64) {
    for &s in slots {
        counts[s as usize] += 1;
        cu[s as usize] += weight;
    }
}

fn sub_load(counts: &mut [usize], cu: &mut [f64], slots: &[u16], weight: f64) {
    for &s in slots {
        counts[s as usize] = counts[s as usize].saturating_sub(1);
        cu[s as usize] = (cu[s as usize] - weight).max(0.0);
    }
}

fn build_histogram(jobs: &[ScheduledJobInput], job_slots: &[Vec<u16>]) -> Vec<SlotLoad> {
    let mut map: BTreeMap<u16, (usize, f64, Vec<String>)> = BTreeMap::new();
    for (job, slots) in jobs.iter().zip(job_slots.iter()) {
        for &s in slots {
            let entry = map.entry(s).or_insert_with(|| (0, 0.0, Vec::new()));
            entry.0 += 1;
            entry.1 += job.estimated_cu_weight.max(0.0);
            entry.2.push(job.item_name.clone());
        }
    }
    map.into_iter()
        .map(|(slot_minute, (job_count, total_cu_weight, mut names))| {
            names.sort();
            SlotLoad {
                slot_minute,
                job_count,
                total_cu_weight: round2(total_cu_weight),
                jobs: names,
            }
        })
        .collect()
}

fn histogram_stats(hist: &[SlotLoad]) -> (usize, f64, usize) {
    let peak_c = hist.iter().map(|s| s.job_count).max().unwrap_or(0);
    let peak_cu = hist
        .iter()
        .map(|s| s.total_cu_weight)
        .fold(0.0f64, f64::max);
    let colliding = hist.iter().filter(|s| s.job_count >= 2).count();
    (peak_c, peak_cu, colliding)
}

fn format_minute_list(minutes: &[u16], horizon: SlotHorizon) -> String {
    minutes
        .iter()
        .map(|&m| match horizon {
            SlotHorizon::Hourly60 => format!(":{:02}", m % 60),
            SlotHorizon::Daily1440 => format!("{:02}:{:02}", m / 60, m % 60),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_cron(minutes: &[u16], frequency_minutes: u16, horizon: SlotHorizon) -> String {
    let first = minutes.first().copied().unwrap_or(0);
    match horizon {
        SlotHorizon::Hourly60 => {
            if frequency_minutes > 0 && frequency_minutes < 60 {
                let mut mins = Vec::new();
                let mut m = first % frequency_minutes;
                while m < 60 {
                    mins.push(m.to_string());
                    m += frequency_minutes;
                }
                format!("{} * * * *", mins.join(","))
            } else {
                format!("{} * * * *", first % 60)
            }
        }
        SlotHorizon::Daily1440 => {
            if frequency_minutes > 0 && frequency_minutes < 60 {
                let mut mins = Vec::new();
                let mut m = (first % 60) % frequency_minutes;
                while m < 60 {
                    mins.push(m.to_string());
                    m += frequency_minutes;
                }
                format!("{} * * * *", mins.join(","))
            } else if frequency_minutes == 60 {
                format!("{} * * * *", first % 60)
            } else if frequency_minutes > 60
                && frequency_minutes < 1440
                && frequency_minutes.is_multiple_of(60)
            {
                let step_h = frequency_minutes / 60;
                let min = first % 60;
                let mut hours = Vec::new();
                let mut h = (first / 60) % step_h;
                while h < 24 {
                    hours.push(h.to_string());
                    h += step_h;
                }
                format!("{min} {} * * *", hours.join(","))
            } else if minutes.len() == 1 {
                format!("{} {} * * *", first % 60, first / 60)
            } else {
                // Group by common minute-of-hour if all share it; otherwise list first.
                let min = first % 60;
                if minutes.iter().all(|&m| m % 60 == min) {
                    let hours: Vec<String> =
                        minutes.iter().map(|&m| (m / 60).to_string()).collect();
                    format!("{min} {} * * *", hours.join(","))
                } else {
                    format!("{} {} * * *", first % 60, first / 60)
                }
            }
        }
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Export the stagger plan as pretty-printed JSON.
pub fn stagger_plan_to_json(plan: &StaggerPlan) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(plan)
}

/// Export the stagger plan as a Markdown report.
pub fn stagger_plan_to_markdown(plan: &StaggerPlan) -> String {
    let mut out = format!(
        "# Fabric Schedule Staggering & Capacity Smoothing Plan\n\nHorizon: **{}**\n\n- Peak concurrency: **{} -> {}** ({:.1}% reduction)\n- Peak CU weight: **{:.2} -> {:.2}** ({:.1}% reduction)\n- Colliding slots: **{} -> {}**\n\n",
        plan.horizon.label(),
        plan.peak_concurrency_before,
        plan.peak_concurrency_after,
        plan.peak_reduction_pct,
        plan.peak_cu_before,
        plan.peak_cu_after,
        plan.cu_peak_reduction_pct,
        plan.colliding_slots_before,
        plan.colliding_slots_after,
    );

    if plan.proposals.is_empty() {
        out.push_str("No scheduled jobs provided.\n");
        return out;
    }

    out.push_str("| Workspace | Item | Type | Old | Proposed | Offset | Suggested Cron | Reason |\n|---|---|---|---|---|---|---|---|\n");
    for p in &plan.proposals {
        let offset_str = if p.offset_minutes > 0 {
            format!("+{}m", p.offset_minutes)
        } else if p.offset_minutes < 0 {
            format!("{}m", p.offset_minutes)
        } else {
            "0m".to_string()
        };
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | `{}` | {} |\n",
            md_cell(&p.workspace),
            md_cell(&p.item_name),
            md_cell(&p.item_type),
            md_cell(&format_minute_list(&p.old_minutes, plan.horizon)),
            md_cell(&format_minute_list(&p.proposed_minutes, plan.horizon)),
            md_cell(&offset_str),
            md_cell(&p.suggested_cron),
            md_cell(&p.reason),
        ));
    }
    out
}

/// Export the stagger plan as CSV.
pub fn stagger_plan_to_csv(plan: &StaggerPlan) -> String {
    let mut out = String::from(
        "workspace,item_name,item_type,pinned,cu_weight,frequency_minutes,old_minutes,proposed_minutes,offset_minutes,suggested_cron,reason\n",
    );
    for p in &plan.proposals {
        let cells = [
            csv_field(&p.workspace),
            csv_field(&p.item_name),
            csv_field(&p.item_type),
            csv_field(if p.pinned { "true" } else { "false" }),
            csv_field(&format!("{:.2}", p.estimated_cu_weight)),
            csv_field(&p.frequency_minutes.to_string()),
            csv_field(&format_minute_list(&p.old_minutes, plan.horizon)),
            csv_field(&format_minute_list(&p.proposed_minutes, plan.horizon)),
            csv_field(&p.offset_minutes.to_string()),
            csv_field(&p.suggested_cron),
            csv_field(&p.reason),
        ];
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

/// Synthetic sample stagger plan showing a top-of-hour collision storm smoothed out.
pub fn sample_stagger_plan() -> StaggerPlan {
    let jobs = vec![
        ScheduledJobInput {
            workspace: "Retail-Analytics-Prod".into(),
            item_name: "Ingest-POS-Events".into(),
            item_type: "DataPipeline".into(),
            current_minutes: vec![0],
            estimated_cu_weight: 4.0,
            frequency_minutes: 60,
            pinned: true,
        },
        ScheduledJobInput {
            workspace: "Retail-Analytics-Prod".into(),
            item_name: "Gold-FactSales-Notebook".into(),
            item_type: "Notebook".into(),
            current_minutes: vec![0],
            estimated_cu_weight: 5.0,
            frequency_minutes: 60,
            pinned: false,
        },
        ScheduledJobInput {
            workspace: "Retail-Analytics-Prod".into(),
            item_name: "Executive-Sales-Model".into(),
            item_type: "SemanticModel".into(),
            current_minutes: vec![0],
            estimated_cu_weight: 4.5,
            frequency_minutes: 60,
            pinned: false,
        },
        ScheduledJobInput {
            workspace: "Finance-Prod".into(),
            item_name: "GL-Reconciliation-Dataflow".into(),
            item_type: "Dataflow".into(),
            current_minutes: vec![0],
            estimated_cu_weight: 3.5,
            frequency_minutes: 60,
            pinned: false,
        },
        ScheduledJobInput {
            workspace: "SupplyChain-Prod".into(),
            item_name: "Inventory-Snapshot-Copy".into(),
            item_type: "CopyJob".into(),
            current_minutes: vec![0],
            estimated_cu_weight: 2.0,
            frequency_minutes: 60,
            pinned: false,
        },
    ];
    optimize_schedules(&jobs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sample::{sample_schedules, sample_tenant};

    #[test]
    fn colliding_schedules_strictly_reduce_peak_concurrency_and_cu() {
        let plan = sample_stagger_plan();
        assert_eq!(plan.horizon, SlotHorizon::Hourly60);
        assert_eq!(plan.peak_concurrency_before, 5);
        assert_eq!(plan.peak_concurrency_after, 1);
        assert!(plan.peak_concurrency_after < plan.peak_concurrency_before);
        assert!(plan.peak_cu_after < plan.peak_cu_before);
        assert_eq!(plan.colliding_slots_before, 1);
        assert_eq!(plan.colliding_slots_after, 0);
        assert!((plan.peak_reduction_pct - 80.0).abs() < 0.01);
    }

    #[test]
    fn pinned_jobs_never_move() {
        let jobs = vec![
            ScheduledJobInput {
                workspace: "Prod".into(),
                item_name: "SLA-Pinned-A".into(),
                item_type: "DataPipeline".into(),
                current_minutes: vec![0],
                estimated_cu_weight: 4.0,
                frequency_minutes: 60,
                pinned: true,
            },
            ScheduledJobInput {
                workspace: "Prod".into(),
                item_name: "SLA-Pinned-B".into(),
                item_type: "SemanticModel".into(),
                current_minutes: vec![0],
                estimated_cu_weight: 4.0,
                frequency_minutes: 60,
                pinned: true,
            },
            ScheduledJobInput {
                workspace: "Prod".into(),
                item_name: "Flexible-C".into(),
                item_type: "Notebook".into(),
                current_minutes: vec![0],
                estimated_cu_weight: 5.0,
                frequency_minutes: 60,
                pinned: false,
            },
        ];

        let plan = optimize_schedules(&jobs);
        assert_eq!(plan.peak_concurrency_before, 3);
        assert_eq!(plan.peak_concurrency_after, 2);

        let a = &plan.proposals[0];
        let b = &plan.proposals[1];
        let c = &plan.proposals[2];
        assert_eq!(a.offset_minutes, 0);
        assert_eq!(a.proposed_minutes, vec![0]);
        assert_eq!(b.offset_minutes, 0);
        assert_eq!(b.proposed_minutes, vec![0]);
        assert_ne!(c.offset_minutes, 0);
    }

    #[test]
    fn daily_cadence_is_preserved_across_multiple_times() {
        let jobs = vec![
            ScheduledJobInput {
                workspace: "Prod".into(),
                item_name: "Model-A".into(),
                item_type: "SemanticModel".into(),
                current_minutes: vec![0, 360, 720, 1080],
                estimated_cu_weight: 4.0,
                frequency_minutes: 1440,
                pinned: true,
            },
            ScheduledJobInput {
                workspace: "Prod".into(),
                item_name: "Model-B".into(),
                item_type: "SemanticModel".into(),
                current_minutes: vec![0, 360, 720, 1080],
                estimated_cu_weight: 4.0,
                frequency_minutes: 1440,
                pinned: false,
            },
        ];

        let plan = optimize_schedules(&jobs);
        assert_eq!(plan.horizon, SlotHorizon::Daily1440);
        assert_eq!(plan.peak_concurrency_before, 2);
        assert_eq!(plan.peak_concurrency_after, 1);

        let b = &plan.proposals[1];
        assert_ne!(b.offset_minutes, 0);
        // Spacing between consecutive runs must remain 360 minutes.
        for pair in b.proposed_minutes.windows(2) {
            assert_eq!(pair[1] - pair[0], 360);
        }
        assert!(b.suggested_cron.ends_with("0,6,12,18 * * *"));
    }

    #[test]
    fn converts_from_schedules_and_exports_json_md_csv() {
        let now = Utc::now();
        let tenant = sample_tenant(now);
        let scheds = sample_schedules(now);
        let jobs = scheduled_jobs_from_schedules(&tenant.inventory, &scheds, now);
        assert!(!jobs.is_empty());

        let plan = optimize_schedules(&jobs);
        let json = stagger_plan_to_json(&plan).expect("json");
        let parsed: StaggerPlan = serde_json::from_str(&json).expect("round-trip");
        assert_eq!(parsed.proposals.len(), plan.proposals.len());

        let md = stagger_plan_to_markdown(&plan).replace("\r\n", "\n");
        assert!(md.contains("# Fabric Schedule Staggering & Capacity Smoothing Plan"));
        assert!(md.contains("Suggested Cron"));

        let csv = stagger_plan_to_csv(&plan).replace("\r\n", "\n");
        assert!(csv.starts_with("workspace,item_name,item_type,pinned"));
    }
}
