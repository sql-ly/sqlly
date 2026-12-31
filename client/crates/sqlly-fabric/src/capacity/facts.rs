//! Figures Microsoft documents, each with its page and the day it was read.
//! They change without notice, so every surface that uses one can show both.

use serde::Serialize;

/// The day every page below was read.
pub const READ_ON: &str = "2026-12-27";

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Figure {
    pub value: f64,
    pub url: &'static str,
    pub read_on: &'static str,
}

const fn figure(value: f64, url: &'static str) -> Figure {
    Figure {
        value,
        url,
        read_on: READ_ON,
    }
}

pub const THROTTLING_URL: &str = "https://learn.microsoft.com/en-us/fabric/enterprise/throttling";
pub const EVENTS_URL: &str = "https://learn.microsoft.com/en-us/fabric/real-time-hub/explore-fabric-capacity-overview-events";
pub const OPERATION_EVENTS_URL: &str = "https://learn.microsoft.com/en-us/fabric/real-time-hub/explore-fabric-capacity-operation-events";
pub const CREATE_STREAM_URL: &str = "https://learn.microsoft.com/en-us/fabric/real-time-hub/create-streams-fabric-capacity-overview-events";
pub const PAUSE_URL: &str = "https://learn.microsoft.com/en-us/fabric/enterprise/pause-resume";
pub const COPILOT_URL: &str =
    "https://learn.microsoft.com/en-us/fabric/fundamentals/copilot-fabric-consumption";
pub const MIRRORING_URL: &str =
    "https://learn.microsoft.com/en-us/fabric/mirroring/overview#cost-of-mirroring";
pub const PIPELINE_URL: &str =
    "https://learn.microsoft.com/en-us/fabric/data-factory/pricing-pipelines";
pub const COPY_JOB_URL: &str =
    "https://learn.microsoft.com/en-us/fabric/data-factory/pricing-copy-job";
pub const SURGE_URL: &str = "https://learn.microsoft.com/en-us/fabric/enterprise/surge-protection";
pub const OVERAGE_URL: &str =
    "https://learn.microsoft.com/en-us/fabric/enterprise/capacity-overage-overview";
pub const ON_DEMAND_URL: &str =
    "https://learn.microsoft.com/en-us/fabric/enterprise/on-demand-billing";
pub const MULTIPLIERS_URL: &str =
    "https://learn.microsoft.com/en-us/fabric/enterprise/on-demand-billing-meters-multipliers";
pub const RESERVATION_URL: &str =
    "https://learn.microsoft.com/en-us/azure/cost-management-billing/reservations/fabric-capacity";
pub const RETAIL_PRICES_URL: &str =
    "https://learn.microsoft.com/en-us/rest/api/cost-management/retail-prices/azure-retail-prices";
pub const ESTIMATOR_DOC_URL: &str =
    "https://learn.microsoft.com/en-us/fabric/enterprise/fabric-sku-estimator";
/// Microsoft's web calculator. It has no public API.
pub const ESTIMATOR_URL: &str = "https://aka.ms/fabricskuestimator";
pub const ONELAKE_CONSUMPTION_URL: &str =
    "https://learn.microsoft.com/en-us/fabric/onelake/onelake-consumption";

/// Throttling starts when a threshold percentage exceeds this.
pub const THROTTLE_AT_PCT: Figure = figure(100.0, EVENTS_URL);
/// Delay added to interactive work in the first stage, in seconds.
pub const INTERACTIVE_DELAY_SECS: Figure = figure(20.0, THROTTLING_URL);
/// Future minutes of capacity whose use starts the interactive delay.
pub const DELAY_WINDOW_MINUTES: Figure = figure(10.0, THROTTLING_URL);
/// Future minutes whose use rejects interactive work.
pub const INTERACTIVE_REJECTION_WINDOW_MINUTES: Figure = figure(60.0, THROTTLING_URL);
/// Future hours whose use rejects everything.
pub const BACKGROUND_REJECTION_WINDOW_HOURS: Figure = figure(24.0, THROTTLING_URL);
/// Length of one Summary window, in seconds.
pub const WINDOW_SECS: Figure = figure(30.0, EVENTS_URL);
/// Windows above this percentage are pauses, not load.
pub const PAUSE_SPIKE_PCT: Figure = figure(500.0, EVENTS_URL);

/// CU seconds per 1,000 Copilot tokens.
pub const COPILOT_INPUT: Figure = figure(100.0, COPILOT_URL);
pub const COPILOT_CACHED_INPUT: Figure = figure(10.0, COPILOT_URL);
pub const COPILOT_OUTPUT: Figure = figure(400.0, COPILOT_URL);

/// Free replica storage per provisioned capacity unit, in TB. F0 has none,
/// and it does not apply while the capacity is paused.
pub const MIRROR_FREE_TB_PER_CU: Figure = figure(1.0, MIRRORING_URL);
/// Azure prices storage in binary units: the 50 TB tier of Blob Storage
/// starts at 51,200 GB in the Retail Prices API.
pub const GB_PER_TB: Figure = figure(1024.0, "https://prices.azure.com/api/retail/prices");

/// CU hours per hour of copying for each throughput resource used.
pub const COPY_FULL_CU_HOURS: Figure = figure(1.5, PIPELINE_URL);
pub const COPY_INCREMENTAL_CU_HOURS: Figure = figure(3.0, COPY_JOB_URL);
/// CU hours per activity run that is not a copy.
pub const ORCHESTRATION_CU_HOURS: Figure = figure(0.0056, PIPELINE_URL);

/// Capacity overage is charged at this many times the pay-as-you-go rate.
pub const OVERAGE_MULTIPLIER: Figure = figure(3.0, OVERAGE_URL);
