use serde::{Deserialize, Serialize};

/// GPU models spotquote prices. Names follow the clouds' own model names; see
/// `docs/cli.md` for the machines each cloud sells with them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
pub enum GpuType {
    #[value(name = "H100")]
    H100,
    #[value(name = "H200")]
    H200,
    #[value(name = "A100")]
    A100,
    #[value(name = "B200")]
    B200,
    #[value(name = "B300")]
    B300,
    #[value(name = "GB200")]
    GB200,
    #[value(name = "GB300")]
    GB300,
    #[value(name = "L4")]
    L4,
    #[value(name = "L40S")]
    L40S,
    #[value(name = "A10G")]
    A10G,
    #[value(name = "A10")]
    A10,
    #[value(name = "T4")]
    T4,
    #[value(name = "T4G")]
    T4G,
    #[value(name = "V100")]
    V100,
    #[value(name = "M60")]
    M60,
    #[value(name = "RTXPRO6000")]
    RtxPro6000,
    #[value(name = "RTXPRO4500")]
    RtxPro4500,
    #[value(name = "MI300X")]
    MI300X,
    #[value(name = "MI25")]
    MI25,
    #[value(name = "V620")]
    V620,
    #[value(name = "V710")]
    V710,
}
impl GpuType {
    pub fn name(self) -> &'static str {
        match self {
            Self::H100 => "H100",
            Self::H200 => "H200",
            Self::A100 => "A100",
            Self::B200 => "B200",
            Self::B300 => "B300",
            Self::GB200 => "GB200",
            Self::GB300 => "GB300",
            Self::L4 => "L4",
            Self::L40S => "L40S",
            Self::A10G => "A10G",
            Self::A10 => "A10",
            Self::T4 => "T4",
            Self::T4G => "T4G",
            Self::V100 => "V100",
            Self::M60 => "M60",
            Self::RtxPro6000 => "RTXPRO6000",
            Self::RtxPro4500 => "RTXPRO4500",
            Self::MI300X => "MI300X",
            Self::MI25 => "MI25",
            Self::V620 => "V620",
            Self::V710 => "V710",
        }
    }
    /// Other spellings a cloud uses for this model, matched as whole phrases.
    fn aliases(self) -> &'static [&'static str] {
        match self {
            // AWS, Azure's docs, and Nebius's gpu-rtx6000 platforms.
            Self::RtxPro6000 => &["RTX PRO Server 6000", "RTX PRO 6000", "RTX6000"],
            Self::RtxPro4500 => &["RTX PRO 4500"],
            _ => &[],
        }
    }
    pub fn aws_instances(self) -> impl Iterator<Item = &'static str> {
        AWS_INSTANCES
            .iter()
            .filter(move |(_, model, _)| *model == self)
            .map(|(name, _, _)| *name)
    }
    pub fn aws_families(self) -> Vec<&'static str> {
        let mut families: Vec<_> = self
            .aws_instances()
            .filter_map(|name| name.split_once('.').map(|(family, _)| family))
            .collect();
        families.dedup();
        families
    }
}

pub fn matches_text(types: &[GpuType], text: &str) -> bool {
    let upper = text.to_ascii_uppercase();
    types.is_empty()
        || text
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| {
                types
                    .iter()
                    .any(|gpu| word.eq_ignore_ascii_case(gpu.name()))
            })
        || types.iter().any(|gpu| {
            gpu.aliases()
                .iter()
                .any(|alias| upper.contains(&alias.to_ascii_uppercase()))
        })
}

pub fn matches_aws(types: &[GpuType], instance: &str) -> bool {
    let family = instance.split('.').next().unwrap_or("");
    types.is_empty() || types.iter().any(|gpu| gpu.aws_families().contains(&family))
}

/// A GPU model, optionally constrained to its physical count in one VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct GpuSelector {
    pub model: GpuType,
    pub count: Option<u32>,
}
impl std::str::FromStr for GpuSelector {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (model, count) = value
            .split_once(':')
            .map_or((value, None), |(m, c)| (m, Some(c)));
        let model = <GpuType as clap::ValueEnum>::from_str(model, true).map_err(|_| {
            let names: Vec<_> = <GpuType as clap::ValueEnum>::value_variants()
                .iter()
                .map(|m| m.name())
                .collect();
            format!(
                "supported GPU models: {} (optionally :COUNT)",
                names.join(", ")
            )
        })?;
        let count = count
            .map(|c| {
                c.parse::<u32>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| "GPU count must be a positive integer".to_owned())
            })
            .transpose()?;
        Ok(Self { model, count })
    }
}
impl TryFrom<String> for GpuSelector {
    type Error = String;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}
impl From<GpuSelector> for String {
    fn from(value: GpuSelector) -> String {
        value.count.map_or_else(
            || value.model.name().into(),
            |n| format!("{}:{n}", value.model.name()),
        )
    }
}
pub fn matches_selection(selectors: &[GpuSelector], model: &str, count: u32) -> bool {
    selectors.is_empty()
        || selectors
            .iter()
            .any(|s| matches_text(&[s.model], model) && s.count.is_none_or(|n| n == count))
}
pub fn aws_count(instance: &str) -> Option<u32> {
    AWS_INSTANCES
        .iter()
        .find(|(name, _, _)| *name == instance)
        .map(|(_, _, count)| *count)
}
pub fn aws_selector_values(selectors: &[GpuSelector]) -> Vec<String> {
    let mut values = Vec::new();
    for s in selectors {
        values.extend(
            s.model
                .aws_instances()
                .filter(|name| s.count.is_none_or(|n| aws_count(name) == Some(n)))
                .map(str::to_owned),
        );
        if s.count.is_none() {
            values.extend(s.model.aws_families().into_iter().map(str::to_owned));
        }
    }
    values.sort();
    values.dedup();
    values
}
/// AWS GPU instance types and their whole GPUs, from EC2 DescribeInstanceTypes.
/// Fractional-GPU types (g6f, gr6f) are left out.
pub const AWS_INSTANCES: &[(&str, GpuType, u32)] = &[
    ("p5.4xlarge", GpuType::H100, 1),
    ("p5.48xlarge", GpuType::H100, 8),
    ("p5e.48xlarge", GpuType::H200, 8),
    ("p5en.48xlarge", GpuType::H200, 8),
    ("p4d.24xlarge", GpuType::A100, 8),
    ("p4de.24xlarge", GpuType::A100, 8),
    ("p6-b200.48xlarge", GpuType::B200, 8),
    ("p6-b300.48xlarge", GpuType::B300, 8),
    ("p6e-gb200.36xlarge", GpuType::GB200, 4),
    ("g5.xlarge", GpuType::A10G, 1),
    ("g5.2xlarge", GpuType::A10G, 1),
    ("g5.4xlarge", GpuType::A10G, 1),
    ("g5.8xlarge", GpuType::A10G, 1),
    ("g5.12xlarge", GpuType::A10G, 4),
    ("g5.16xlarge", GpuType::A10G, 1),
    ("g5.24xlarge", GpuType::A10G, 4),
    ("g5.48xlarge", GpuType::A10G, 8),
    ("g6.xlarge", GpuType::L4, 1),
    ("g6.2xlarge", GpuType::L4, 1),
    ("g6.4xlarge", GpuType::L4, 1),
    ("g6.8xlarge", GpuType::L4, 1),
    ("g6.12xlarge", GpuType::L4, 4),
    ("g6.16xlarge", GpuType::L4, 1),
    ("g6.24xlarge", GpuType::L4, 4),
    ("g6.48xlarge", GpuType::L4, 8),
    ("gr6.4xlarge", GpuType::L4, 1),
    ("gr6.8xlarge", GpuType::L4, 1),
    ("g6e.xlarge", GpuType::L40S, 1),
    ("g6e.2xlarge", GpuType::L40S, 1),
    ("g6e.4xlarge", GpuType::L40S, 1),
    ("g6e.8xlarge", GpuType::L40S, 1),
    ("g6e.12xlarge", GpuType::L40S, 4),
    ("g6e.16xlarge", GpuType::L40S, 1),
    ("g6e.24xlarge", GpuType::L40S, 4),
    ("g6e.48xlarge", GpuType::L40S, 8),
    ("g4dn.xlarge", GpuType::T4, 1),
    ("g4dn.2xlarge", GpuType::T4, 1),
    ("g4dn.4xlarge", GpuType::T4, 1),
    ("g4dn.8xlarge", GpuType::T4, 1),
    ("g4dn.12xlarge", GpuType::T4, 4),
    ("g4dn.16xlarge", GpuType::T4, 1),
    ("g4dn.metal", GpuType::T4, 8),
    ("g5g.xlarge", GpuType::T4G, 1),
    ("g5g.2xlarge", GpuType::T4G, 1),
    ("g5g.4xlarge", GpuType::T4G, 1),
    ("g5g.8xlarge", GpuType::T4G, 1),
    ("g5g.16xlarge", GpuType::T4G, 2),
    ("g5g.metal", GpuType::T4G, 2),
    ("p3dn.24xlarge", GpuType::V100, 8),
    ("g7e.2xlarge", GpuType::RtxPro6000, 1),
    ("g7e.4xlarge", GpuType::RtxPro6000, 1),
    ("g7e.8xlarge", GpuType::RtxPro6000, 1),
    ("g7e.12xlarge", GpuType::RtxPro6000, 2),
    ("g7e.24xlarge", GpuType::RtxPro6000, 4),
    ("g7e.48xlarge", GpuType::RtxPro6000, 8),
    ("g7.2xlarge", GpuType::RtxPro4500, 1),
    ("g7.4xlarge", GpuType::RtxPro4500, 1),
    ("g7.8xlarge", GpuType::RtxPro4500, 1),
    ("g7.12xlarge", GpuType::RtxPro4500, 2),
    ("g7.24xlarge", GpuType::RtxPro4500, 4),
    ("g7.48xlarge", GpuType::RtxPro4500, 8),
    ("g7.metal", GpuType::RtxPro4500, 8),
];
/// Azure GPU VM sizes and their whole GPUs, from each size series' documentation.
/// Sizes with a fraction of a GPU are left out; Azure's Resource SKUs report
/// them as one GPU.
pub const AZURE_SHAPES: &[(&str, GpuType, u32)] = &[
    ("Standard_NC40ads_H100_v5", GpuType::H100, 1),
    ("Standard_NCC40ads_H100_v5", GpuType::H100, 1),
    ("Standard_NC80adis_H100_v5", GpuType::H100, 2),
    ("Standard_ND96isr_H100_v5", GpuType::H100, 8),
    ("Standard_ND96isr_H200_v5", GpuType::H200, 8),
    ("Standard_NC24ads_A100_v4", GpuType::A100, 1),
    ("Standard_NC48ads_A100_v4", GpuType::A100, 2),
    ("Standard_NC96ads_A100_v4", GpuType::A100, 4),
    ("Standard_ND96asr_v4", GpuType::A100, 8),
    ("Standard_ND96amsr_A100_v4", GpuType::A100, 8),
    ("Standard_ND128isr_NDR_GB200_v6", GpuType::GB200, 4),
    ("Standard_ND128isr_GB300_v6", GpuType::GB300, 4),
    ("Standard_ND128isrG5_GB300_v6", GpuType::GB300, 4),
    ("Standard_ND96isr_MI300X_v5", GpuType::MI300X, 8),
    (
        "Standard_NC144ds_xl_RTXPRO6000BSE_v6",
        GpuType::RtxPro6000,
        1,
    ),
    (
        "Standard_NC288ds_xl_RTXPRO6000BSE_v6",
        GpuType::RtxPro6000,
        2,
    ),
    (
        "Standard_NC144lds_xl_RTXPRO6000BSE_v6",
        GpuType::RtxPro6000,
        1,
    ),
    (
        "Standard_NC288lds_xl_RTXPRO6000BSE_v6",
        GpuType::RtxPro6000,
        2,
    ),
    ("Standard_NV36ads_A10_v5", GpuType::A10, 1),
    ("Standard_NV36adms_A10_v5", GpuType::A10, 1),
    ("Standard_NV72ads_A10_v5", GpuType::A10, 2),
    ("Standard_NC4as_T4_v3", GpuType::T4, 1),
    ("Standard_NC8as_T4_v3", GpuType::T4, 1),
    ("Standard_NC16as_T4_v3", GpuType::T4, 1),
    ("Standard_NC64as_T4_v3", GpuType::T4, 4),
    ("Standard_NC6s_v3", GpuType::V100, 1),
    ("Standard_NC12s_v3", GpuType::V100, 2),
    ("Standard_NC24s_v3", GpuType::V100, 4),
    ("Standard_NC24rs_v3", GpuType::V100, 4),
    ("Standard_NV12s_v3", GpuType::M60, 1),
    ("Standard_NV24s_v3", GpuType::M60, 2),
    ("Standard_NV48s_v3", GpuType::M60, 4),
    ("Standard_NV32as_v4", GpuType::MI25, 1),
    ("Standard_NG32ads_V620_v1", GpuType::V620, 1),
    ("Standard_NG32adms_V620_v1", GpuType::V620, 1),
    ("Standard_NV24ads_V710_v5", GpuType::V710, 1),
    ("Standard_NV28adms_V710_v5", GpuType::V710, 1),
];
pub fn azure_shape(name: &str) -> Option<(GpuType, u32)> {
    AZURE_SHAPES
        .iter()
        .find(|(n, _, _)| *n == name)
        .map(|(_, g, n)| (*g, *n))
}
/// The model of each accelerator type GCP's GPU machine types list.
const GCP_ACCELERATORS: &[(&str, GpuType)] = &[
    ("nvidia-tesla-a100", GpuType::A100),
    ("nvidia-a100-80gb", GpuType::A100),
    ("nvidia-h100-80gb", GpuType::H100),
    ("nvidia-h100-mega-80gb", GpuType::H100),
    ("nvidia-h200-141gb", GpuType::H200),
    ("nvidia-b200", GpuType::B200),
    ("nvidia-gb200", GpuType::GB200),
    ("nvidia-gb300", GpuType::GB300),
    ("nvidia-l4", GpuType::L4),
    ("nvidia-rtx-pro-6000", GpuType::RtxPro6000),
];
pub fn gcp_accelerator(kind: &str) -> Option<GpuType> {
    GCP_ACCELERATORS
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, g)| *g)
}

#[cfg(test)]
mod selector_tests {
    use super::*;
    #[test]
    fn model_and_count_are_paired_not_independent_filters() {
        let selectors = vec!["h100:1".parse().unwrap(), "A100:8".parse().unwrap()];
        assert!(matches_selection(&selectors, "H100", 1));
        assert!(matches_selection(&selectors, "A100", 8));
        assert!(!matches_selection(&selectors, "H100", 8));
        assert!(!matches_selection(&selectors, "A100", 1));
        assert_eq!(
            aws_selector_values(&selectors),
            ["p4d.24xlarge", "p4de.24xlarge", "p5.4xlarge"]
        );
        assert!(matches_selection(&["H100".parse().unwrap()], "H100", 8));
        // Fetch filters use the same matching: Nebius's gpu-rtx6000 platforms are
        // RTX PRO 6000, and A10 is neither A10G nor A100.
        assert!(matches_text(&[GpuType::RtxPro6000], "gpu-rtx6000-a"));
        assert!(!matches_text(&[GpuType::A10], "NVIDIA A10G"));
        assert!(!matches_text(&[GpuType::A10], "Nvidia Tesla A100 GPU"));
        for invalid in [
            "H100:0", "H100:-1", "H100:1.5", "H100:", "H100:1:8", "H1000:1",
        ] {
            assert!(invalid.parse::<GpuSelector>().is_err(), "{invalid}");
        }
    }
    #[test]
    fn gcp_keeps_shared_components_but_excludes_incompatible_machine_families() {
        let sku = serde_json::json!({
            "description": "Nvidia H100 80GB Mega GPU running in region",
            "category": {"resourceGroup": "GPU"}
        });
        assert!(!crate::providers::gcp::selected_sku_for(
            &sku,
            &[GpuType::H100],
            &["H100:1".parse().unwrap()]
        ));
        assert!(crate::providers::gcp::selected_sku_for(
            &sku,
            &[GpuType::H100],
            &["H100:8".parse().unwrap()]
        ));
        let shared = serde_json::json!({
            "description": "Spot Preemptible A3 Instance Core running in region",
            "category": {"resourceGroup": "CPU"}
        });
        assert!(crate::providers::gcp::selected_sku_for(
            &shared,
            &[GpuType::H100],
            &["H100:1".parse().unwrap()]
        ));
        // Every rate `prices` needs for the selected model's machines.
        for (description, group, selector, kept) in [
            ("RTX 6000 96GB running in Iowa", "GPU", "RTXPRO6000:8", true),
            (
                "Spot Preemptible G4 Instance Core",
                "CPU",
                "RTXPRO6000",
                true,
            ),
            ("G2 Instance Ram running in Iowa", "RAM", "L4:2", true),
            ("G4 Instance Ram running in Iowa", "RAM", "L4", false),
            (
                "Spot Preemptible A4 Nvidia B200 (1 gpu slice) running in Americas",
                "GPU",
                "B200:8",
                true,
            ),
            (
                "Spot Preemptible A3Ultra Instance Core",
                "CPU",
                "H200:8",
                true,
            ),
            ("SSD backed Local Storage", "LocalSSD", "H200:8", true),
            (
                "A3Plus Instance Ram running in Tokyo",
                "RAM",
                "H100:8",
                true,
            ),
            (
                "Nvidia H100 80GB Plus GPU running in Americas",
                "GPU",
                "H100:8",
                true,
            ),
            (
                "A3Plus Instance Ram running in Tokyo",
                "RAM",
                "H100:1",
                false,
            ),
            (
                "Nvidia H100 80GB Plus GPU running in Americas",
                "GPU",
                "H100:1",
                false,
            ),
        ] {
            let selector: GpuSelector = selector.parse().unwrap();
            let sku = serde_json::json!({
                "description": description,
                "category": {"resourceGroup": group}
            });
            assert_eq!(
                crate::providers::gcp::selected_sku_for(&sku, &[selector.model], &[selector]),
                kept,
                "{description} for {}",
                String::from(selector)
            );
        }
    }

    #[test]
    fn aws_inventory_checks_actual_count_and_azure_pushes_count_into_query() {
        let selectors = vec!["H100:1".parse().unwrap()];
        let xml = "<response><instanceTypeSet>\
                   <item><instanceType>p5.4xlarge</instanceType><gpuInfo><gpus>\
                   <item><name>H100</name><count>1</count></item></gpus></gpuInfo></item>\
                   <item><instanceType>p5.48xlarge</instanceType><gpuInfo><gpus>\
                   <item><name>H100</name><count>8</count></item></gpus></gpuInfo></item>\
                   </instanceTypeSet><nextToken>next</nextToken></response>";
        let (xml, names) =
            crate::providers::aws::gpu_inventory_selected(xml, &[GpuType::H100], &selectors)
                .unwrap();
        assert_eq!(names, ["p5.4xlarge"]);
        assert!(!xml.contains("p5.48xlarge"));
        assert!(xml.contains("nextToken"));
        let filter = crate::providers::azure::selector_filter(
            crate::model::Selection::Gpu,
            &[GpuType::H100],
            &selectors,
        );
        assert!(filter.contains("Standard_NC40ads_H100_v5"));
        assert!(!filter.contains("Standard_NC80adis_H100_v5"));
        assert!(!filter.contains("Standard_ND96isr_H100_v5"));
        // Azure answers HTTP 400 past 16 `or` conditions; a broad selection
        // falls back to the GPU families alone.
        let every: Vec<GpuType> = <GpuType as clap::ValueEnum>::value_variants().to_vec();
        let broad =
            crate::providers::azure::selector_filter(crate::model::Selection::Gpu, &every, &[]);
        assert_eq!(
            broad,
            crate::providers::azure::retail_filter(crate::model::Selection::Gpu)
        );
        let v100 = crate::providers::azure::selector_filter(
            crate::model::Selection::Gpu,
            &[GpuType::V100],
            &[],
        );
        assert!(v100.contains("armSkuName eq 'Standard_NC6s_v3'"));
        assert!(v100.matches(" or ").count() <= 16);
    }
}
