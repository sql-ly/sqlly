//! The VM sizes an Azure Data Explorer engine can run on.
//!
//! Sizes offered: learn.microsoft.com/azure/data-explorer/manage-cluster-choose-sku
//! and the SKU names of the Microsoft.Kusto/clusters ARM reference. Cores and
//! local disk: each VM series' own page. The service keeps part of that disk
//! for itself and publishes the exact cache size only in the portal.

use super::Decimal;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    /// Many cores per cached gigabyte: high query rates.
    Compute,
    /// Many cached gigabytes per core: long hot windows.
    Storage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sku {
    /// The cluster SKU name ARM takes.
    pub name: &'static str,
    /// The virtual machine whose price applies.
    pub vm: &'static str,
    pub family: Family,
    pub cores: u64,
    /// Local SSD of the VM, in decimal gigabytes as its page lists it.
    pub ssd_gb: Option<u64>,
    /// The cache is attached premium disk, billed on top of the VM.
    pub premium_disk: bool,
}

const fn local(name: &'static str, family: Family, cores: u64, ssd_gb: u64) -> Sku {
    Sku {
        name,
        vm: name,
        family,
        cores,
        ssd_gb: Some(ssd_gb),
        premium_disk: false,
    }
}

const fn attached(name: &'static str, vm: &'static str, cores: u64) -> Sku {
    Sku {
        name,
        vm,
        family: Family::Storage,
        cores,
        ssd_gb: None,
        premium_disk: true,
    }
}

pub const SKUS: &[Sku] = &[
    local("Standard_L8as_v3", Family::Storage, 8, 1_920),
    local("Standard_L16as_v3", Family::Storage, 16, 3_840),
    local("Standard_L32as_v3", Family::Storage, 32, 7_680),
    local("Standard_L8s_v3", Family::Storage, 8, 1_920),
    local("Standard_L16s_v3", Family::Storage, 16, 3_840),
    local("Standard_L32s_v3", Family::Storage, 32, 7_680),
    attached("Standard_E8as_v5+1TB_PS", "Standard_E8as_v5", 8),
    attached("Standard_E8as_v5+2TB_PS", "Standard_E8as_v5", 8),
    attached("Standard_E16as_v5+3TB_PS", "Standard_E16as_v5", 16),
    attached("Standard_E16as_v5+4TB_PS", "Standard_E16as_v5", 16),
    local("Standard_E2ads_v5", Family::Compute, 2, 75),
    local("Standard_E4ads_v5", Family::Compute, 4, 150),
    local("Standard_E8ads_v5", Family::Compute, 8, 300),
    local("Standard_E16ads_v5", Family::Compute, 16, 600),
    local("Standard_E2d_v5", Family::Compute, 2, 75),
    local("Standard_E4d_v5", Family::Compute, 4, 150),
    local("Standard_E8d_v5", Family::Compute, 8, 300),
    local("Standard_E16d_v5", Family::Compute, 16, 600),
    local("Standard_E2d_v4", Family::Compute, 2, 75),
    local("Standard_E4d_v4", Family::Compute, 4, 150),
    local("Standard_E8d_v4", Family::Compute, 8, 300),
    local("Standard_E16d_v4", Family::Compute, 16, 600),
    local("Standard_D11_v2", Family::Compute, 2, 100),
    local("Standard_D12_v2", Family::Compute, 4, 200),
    local("Standard_D13_v2", Family::Compute, 8, 400),
    local("Standard_D14_v2", Family::Compute, 16, 800),
    local("Standard_D16d_v5", Family::Compute, 16, 600),
    local("Standard_D32d_v5", Family::Compute, 32, 1_200),
];

pub fn sku(name: &str) -> Option<&'static Sku> {
    SKUS.iter().find(|s| s.name == name)
}

impl Sku {
    /// Hot data one node holds at most, in the gigabytes sizes are shown in:
    /// 95% of the local disk is for hot data (learn.microsoft.com/kusto/
    /// management/cache-policy). `None` when the disk is not published.
    pub fn cache_gb(&self) -> Option<Decimal> {
        let bytes = self.ssd_gb?.checked_mul(1_000_000_000)?;
        super::bytes_to_gb(bytes).times(Decimal::parse("0.95")?)
    }

    /// The dev/test SKU, which has one node, no markup and no SLA.
    pub fn is_dev_size(&self) -> bool {
        self.name == "Standard_D11_v2"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique_and_safe_in_a_price_filter() {
        for (i, a) in SKUS.iter().enumerate() {
            assert!(SKUS[i + 1..].iter().all(|b| b.name != a.name), "{}", a.name);
            assert!(
                a.vm.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                "{}",
                a.vm
            );
            assert_eq!(a.premium_disk, a.name.contains("_PS"));
            assert_eq!(a.premium_disk, a.cache_gb().is_none());
        }
        // 1.92 TB is 1,788 GB of 2^30 bytes; 95% of it is 1,698.
        let cache = sku("Standard_L8as_v3").and_then(Sku::cache_gb).unwrap();
        assert_eq!(cache.ceil(), 1_699);
    }
}
