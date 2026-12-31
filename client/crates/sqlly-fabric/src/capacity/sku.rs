//! F SKU names, their capacity units, and Azure region names.

/// Capacity units of the provisioned F SKUs, from
/// <https://learn.microsoft.com/en-us/fabric/enterprise/capacity-overage-overview>
/// (read 2026-12-27).
pub const F_SKU_UNITS: [u32; 13] = [2, 4, 8, 16, 32, 64, 128, 256, 512, 1024, 2048, 4096, 8192];

/// The capacity units of an F SKU name such as `F64`. `F0`, which has none
/// and bills on demand only, gives 0. `None` for P, A, EM and trial SKUs:
/// those have no per-unit Azure price, so nothing is priced for them.
pub fn f_sku_units(sku: &str) -> Option<u32> {
    let digits = sku.trim().strip_prefix(['F', 'f'])?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let units: u32 = digits.parse().ok()?;
    (units == 0 || F_SKU_UNITS.contains(&units)).then_some(units)
}

/// The smallest F SKU with at least `units`; `None` above the largest.
pub fn smallest_f_sku(units: f64) -> Option<u32> {
    if !units.is_finite() {
        return None;
    }
    F_SKU_UNITS.into_iter().find(|u| f64::from(*u) >= units)
}

/// The Azure name of a region from its display name: `West US 2` becomes
/// `westus2`. A name already in that form is unchanged.
pub fn arm_region(display: &str) -> String {
    display
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_f_skus_have_priced_units() {
        assert_eq!(f_sku_units("F64"), Some(64));
        assert_eq!(f_sku_units(" f8192 "), Some(8192));
        assert_eq!(f_sku_units("F0"), Some(0));
        for other in ["P1", "FT1", "F", "F3", "F-2", "EM3", ""] {
            assert_eq!(f_sku_units(other), None, "{other}");
        }
    }

    #[test]
    fn sizes_round_up_and_stop_at_the_largest() {
        assert_eq!(smallest_f_sku(0.0), Some(2));
        assert_eq!(smallest_f_sku(64.0), Some(64));
        assert_eq!(smallest_f_sku(64.1), Some(128));
        assert_eq!(smallest_f_sku(9000.0), None);
        assert_eq!(smallest_f_sku(f64::NAN), None);
    }

    #[test]
    fn region_names_become_azure_names() {
        assert_eq!(arm_region("West US 2"), "westus2");
        assert_eq!(arm_region("West Central US"), "westcentralus");
        assert_eq!(arm_region("eastus2"), "eastus2");
    }
}
