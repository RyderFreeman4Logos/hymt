//! Versioned, explicit model metadata for supported Tencent translation models.
//!
//! A profile is selected explicitly from `[endpoint].profile`; `Generic` keeps
//! unknown models usable while withholding family-specific tokenizer guarantees.
//! Profile sampler guidance is for service deployment documentation, never
//! automatic request-payload injection.

use crate::config::{GenerationSettings, Setting};
use sha2::{Digest, Sha256};

/// The architecture family behind a supported translation model profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchitectureVariant {
    /// No architecture claim is made for an untested generic model.
    Unknown,
    /// The 1.8B dense Hunyuan variant.
    Dense1_8B,
    /// The 7B dense Hunyuan variant.
    Dense7B,
    /// The 30B total-parameter, 3B-active mixture-of-experts variant.
    MoE30BA3B,
}

impl ArchitectureVariant {
    /// Stable human-readable architecture label for diagnostics.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Dense1_8B => "1.8B dense",
            Self::Dense7B => "7B dense",
            Self::MoE30BA3B => "30B-A3B MoE",
        }
    }
}

/// Immutable upstream source identity for a model or tokenizer artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpstreamSource {
    /// Hugging Face model repository.
    pub repo: &'static str,
    /// Immutable upstream revision used for this profile.
    pub revision: &'static str,
}

/// Supported Tencent model profiles plus a deliberately untested generic mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelProfile {
    /// Tencent Hy-MT2 1.8B dense model.
    HyMt2_1_8b,
    /// Tencent Hy-MT2 7B dense model.
    HyMt2_7b,
    /// Tencent Hy-MT2 30B-A3B mixture-of-experts model.
    HyMt2_30bA3b,
    /// Tencent Hy-MT3 7B dense model.
    HyMt3_7b,
    /// Unknown or untested model with no family-specific guarantees.
    Generic,
}

const HY_MT2_1_8B: UpstreamSource = UpstreamSource {
    repo: "tencent/Hy-MT2-1.8B",
    revision: "9a341cd1b679d3efd23b46e847b01745a71ed792",
};
const HY_MT2_7B: UpstreamSource = UpstreamSource {
    repo: "tencent/Hy-MT2-7B",
    revision: "9b0eb4e8f001def3e5ff6469a0ac96fdb39ec223",
};
const HY_MT2_30B_A3B: UpstreamSource = UpstreamSource {
    repo: "tencent/Hy-MT2-30B-A3B",
    revision: "d3ead4dba61c09aac60a261a96ad1df3e705febb",
};
const HY_MT3_7B: UpstreamSource = UpstreamSource {
    repo: "tencent/Hy-MT3-7B",
    revision: "769b1a2c00af445807aa1b623a43f21549b9feae",
};

// Xylolabs/Hy-MT3-7B-GGUF at 5e67887fe9732e6fd47f90101b5631482b3f2c91.
const HY_MT3_GGUF: &[(&str, &str, &str)] = &[
    (
        "hy-mt3-7b-q6_k-90aa8361",
        "90aa836140f0bacf326f6d6f2ff768ea1fac395330f43dff7f2f20083c87d530",
        "Hy-MT3-7B-Q6_K.gguf",
    ),
    (
        "hy-mt3-7b-q5_k_m-7e484d81",
        "7e484d81df7837bc8b3a5f8422b300b94b11d28d0d6820253390a2f4adbe7449",
        "Hy-MT3-7B-Q5_K_M.gguf",
    ),
    (
        "hy-mt3-7b-q4_k_m-67d31e8e",
        "67d31e8e4de2eb89a30af8515ee38be4ddf3b9db56d12f809bd85e1637ee68b8",
        "Hy-MT3-7B-Q4_K_M.gguf",
    ),
];
const HY_MT3_ALIASES: &[&str] = &[HY_MT3_GGUF[0].0, HY_MT3_GGUF[1].0, HY_MT3_GGUF[2].0];

impl ModelProfile {
    /// Parse an explicit stable profile identifier from configuration.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "hy_mt2_1_8b" => Some(Self::HyMt2_1_8b),
            "hy_mt2_7b" => Some(Self::HyMt2_7b),
            "hy_mt2_30b_a3b" => Some(Self::HyMt2_30bA3b),
            "hy_mt3_7b" => Some(Self::HyMt3_7b),
            "generic" => Some(Self::Generic),
            _ => None,
        }
    }

    /// Stable identifier persisted in configuration and diagnostics.
    pub const fn id(self) -> &'static str {
        match self {
            Self::HyMt2_1_8b => "hy_mt2_1_8b",
            Self::HyMt2_7b => "hy_mt2_7b",
            Self::HyMt2_30bA3b => "hy_mt2_30b_a3b",
            Self::HyMt3_7b => "hy_mt3_7b",
            Self::Generic => "generic",
        }
    }

    /// Upstream model source pinned for the profile, if it is a tested family member.
    pub const fn model(self) -> Option<&'static UpstreamSource> {
        match self {
            Self::HyMt2_1_8b => Some(&HY_MT2_1_8B),
            Self::HyMt2_7b => Some(&HY_MT2_7B),
            Self::HyMt2_30bA3b => Some(&HY_MT2_30B_A3B),
            Self::HyMt3_7b => Some(&HY_MT3_7B),
            Self::Generic => None,
        }
    }

    /// Exact tokenizer source pinned for the profile.
    ///
    /// Each profile has an independently pinned tokenizer identity. Do
    /// not substitute another variant's tokenizer without a compatibility test.
    pub const fn tokenizer(self) -> Option<&'static UpstreamSource> {
        self.model()
    }

    /// Identity of the pinned upstream chat template used for local request
    /// budgeting. Generic profiles deliberately return no identity because the
    /// endpoint's template is not known to hymt.
    pub const fn chat_template_identity(self) -> Option<&'static str> {
        match self {
            Self::HyMt2_1_8b => Some(
                "tencent/Hy-MT2-1.8B@9a341cd1b679d3efd23b46e847b01745a71ed792/chat_template.jinja",
            ),
            Self::HyMt2_7b => Some(
                "tencent/Hy-MT2-7B@9b0eb4e8f001def3e5ff6469a0ac96fdb39ec223/chat_template.jinja",
            ),
            Self::HyMt2_30bA3b => Some(
                "tencent/Hy-MT2-30B-A3B@d3ead4dba61c09aac60a261a96ad1df3e705febb/chat_template.jinja",
            ),
            Self::HyMt3_7b => Some(
                "tencent/Hy-MT3-7B@769b1a2c00af445807aa1b623a43f21549b9feae/chat_template.jinja",
            ),
            Self::Generic => None,
        }
    }

    /// Render the exact one-user-message chat prompt emitted by hymt's
    /// OpenAI-compatible client, including the generation marker.
    ///
    /// These compact renderings are derived from the `chat_template.jinja`
    /// files pinned by [`Self::chat_template_identity`]. They intentionally do
    /// not try to discover arbitrary server templates: an unknown profile must
    /// use the explicit approximate budgeting path instead.
    pub fn render_chat_user_prompt(self, prompt: &str) -> Option<String> {
        match self {
            Self::HyMt2_1_8b => Some(format!(
                "<｜hy_begin▁of▁sentence｜><｜hy_User｜>{prompt}<｜hy_Assistant｜>"
            )),
            // Tencent's pinned MT3 template independently yields the same
            // framing as MT2 7B for exactly one user message.
            Self::HyMt2_7b | Self::HyMt3_7b => Some(format!("<|startoftext|>{prompt}<|extra_0|>")),
            Self::HyMt2_30bA3b => Some(format!(
                "<｜hy_begin▁of▁sentence｜><｜reasoning_mode｜>reasoning_effort:no_think<｜hy_User｜>{prompt}<｜hy_Assistant｜><think></think>"
            )),
            Self::Generic => None,
        }
    }

    /// Architecture family, when known.
    pub const fn architecture(self) -> ArchitectureVariant {
        match self {
            Self::HyMt2_1_8b => ArchitectureVariant::Dense1_8B,
            Self::HyMt2_7b | Self::HyMt3_7b => ArchitectureVariant::Dense7B,
            Self::HyMt2_30bA3b => ArchitectureVariant::MoE30BA3B,
            Self::Generic => ArchitectureVariant::Unknown,
        }
    }

    /// Maximum context supported by the upstream model configuration.
    pub const fn max_context_tokens(self) -> u32 {
        match self {
            Self::HyMt2_1_8b | Self::HyMt2_7b | Self::HyMt2_30bA3b | Self::HyMt3_7b => 262_144,
            Self::Generic => 0,
        }
    }

    /// Recommended initial context per Hy-MT3 request from Tencent's model card.
    pub const fn recommended_request_context(self) -> Option<u32> {
        match self {
            Self::HyMt3_7b => Some(8_192),
            _ => None,
        }
    }

    /// Upstream recommended maximum generation length.
    pub const fn recommended_max_output_tokens(self) -> u32 {
        4_096
    }

    /// Known aliases used by compatible GGUF artifacts.
    pub const fn gguf_aliases(self) -> &'static [&'static str] {
        match self {
            Self::HyMt2_1_8b => &["hy-mt2-1.8b", "hy-mt2-1.8b-gguf"],
            Self::HyMt2_7b => &["hy-mt2-7b", "hy-mt2-7b-gguf"],
            Self::HyMt2_30bA3b => &["hy-mt2-30b-a3b", "hy-mt2-30b-a3b-fp8"],
            Self::HyMt3_7b => HY_MT3_ALIASES,
            Self::Generic => &[],
        }
    }

    /// Published GGUF digest encoded by an operator-provisioned candidate alias.
    /// The alias identifies the expected file. It cannot prove what a remote
    /// server has loaded.
    pub fn gguf_sha256(self, alias: &str) -> Option<&'static str> {
        if self == Self::HyMt3_7b {
            return HY_MT3_GGUF
                .iter()
                .find_map(|&(known, digest, _)| (known == alias).then_some(digest));
        }
        None
    }

    /// Exact candidate GGUF basename bound to a recognized artifact alias.
    pub(crate) fn gguf_filename(self, alias: &str) -> Option<&'static str> {
        if self == Self::HyMt3_7b {
            return HY_MT3_GGUF
                .iter()
                .find_map(|&(known, _, filename)| (known == alias).then_some(filename));
        }
        None
    }

    /// Captured `/props.build_info` from supported llama.cpp commit
    /// `074f1f3f730c1d17f34645d62c1859c74bedbdd8`. Other build forms are unverified.
    pub(crate) const fn llama_cpp_runtime_build(self) -> Option<&'static str> {
        match self {
            Self::HyMt3_7b => Some("b1-074f1f3"),
            _ => None,
        }
    }

    /// Digest of the pinned UTF-8 chat template, where runtime verification is required.
    pub const fn chat_template_sha256(self) -> Option<&'static str> {
        match self {
            Self::HyMt3_7b => {
                Some("788ac16c5d7bfefc28655928ad524c8f378a44cb24d24fb125d6a5859b167677")
            }
            _ => None,
        }
    }

    /// Whether a server template is identical to this profile's pinned template.
    pub fn matches_chat_template(self, template: &str) -> bool {
        self.chat_template_sha256()
            .is_some_and(|digest| format!("{:x}", Sha256::digest(template.as_bytes())) == digest)
    }

    /// Digest of the pinned tokenizer file for profiles that verify local bytes.
    pub const fn tokenizer_sha256(self) -> Option<&'static str> {
        match self {
            Self::HyMt3_7b => {
                Some("4185389a69284fdd3ebf737c6120bbeee36cbed9763151fa5bac5986a39e05d4")
            }
            _ => None,
        }
    }

    /// Semantic upstream sampling guidance for service deployment.
    ///
    /// These values document upstream recommendations and are not merged
    /// into client requests. The inference service owns default sampling until
    /// an explicit `[inference.override]` value is configured.
    pub const fn generation_defaults(self) -> GenerationSettings {
        match self {
            Self::HyMt2_1_8b | Self::HyMt2_7b | Self::HyMt3_7b => GenerationSettings {
                temperature: Setting::Value(0.7),
                top_p: Setting::Value(0.6),
                top_k: Setting::Value(20),
                repetition_penalty: Setting::Value(1.05),
                min_p: Setting::ServerDefault,
                repeat_last_n: Setting::ServerDefault,
            },
            Self::HyMt2_30bA3b => GenerationSettings {
                temperature: Setting::Value(0.7),
                top_p: Setting::Value(1.0),
                top_k: Setting::Disabled,
                repetition_penalty: Setting::Value(1.0),
                min_p: Setting::ServerDefault,
                repeat_last_n: Setting::ServerDefault,
            },
            Self::Generic => GenerationSettings::server_defaults(),
        }
    }

    /// Whether this profile is deliberately operating without tested assumptions.
    pub const fn is_generic(self) -> bool {
        matches!(self, Self::Generic)
    }
}

#[cfg(test)]
mod tests {
    use super::ModelProfile;

    #[test]
    fn mt3_aliases_bind_candidate_filenames_and_the_captured_build() {
        let profile = ModelProfile::HyMt3_7b;
        assert_eq!(profile.llama_cpp_runtime_build(), Some("b1-074f1f3"));
        for (alias, filename) in profile.gguf_aliases().iter().zip([
            "Hy-MT3-7B-Q6_K.gguf",
            "Hy-MT3-7B-Q5_K_M.gguf",
            "Hy-MT3-7B-Q4_K_M.gguf",
        ]) {
            assert_eq!(profile.gguf_filename(alias), Some(filename));
            assert!(profile.gguf_sha256(alias).is_some());
        }
        assert_eq!(profile.gguf_filename("unknown"), None);
        for other in [ModelProfile::Generic, ModelProfile::HyMt2_7b] {
            assert_eq!(other.gguf_filename(profile.gguf_aliases()[0]), None);
            assert_eq!(other.llama_cpp_runtime_build(), None);
        }
    }

    #[test]
    fn renders_pinned_single_user_chat_templates() {
        for (profile, expected) in [
            (
                ModelProfile::HyMt2_1_8b,
                "<｜hy_begin▁of▁sentence｜><｜hy_User｜>P<｜hy_Assistant｜>",
            ),
            (ModelProfile::HyMt2_7b, "<|startoftext|>P<|extra_0|>"),
            (ModelProfile::HyMt3_7b, "<|startoftext|>P<|extra_0|>"),
            (
                ModelProfile::HyMt2_30bA3b,
                "<｜hy_begin▁of▁sentence｜><｜reasoning_mode｜>reasoning_effort:no_think<｜hy_User｜>P<｜hy_Assistant｜><think></think>",
            ),
        ] {
            assert_eq!(profile.render_chat_user_prompt("P").as_deref(), Some(expected));
        }
    }
}
