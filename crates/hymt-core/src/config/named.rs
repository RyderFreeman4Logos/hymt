use std::net::{IpAddr, SocketAddr};

use super::*;

const OPENAI_URL: &str = "https://api.openai.com/v1";

pub(super) fn select(data: &mut toml::Table, name: &str) -> Result<(), CoreError> {
    let error = |message: &str| CoreError::Config(format!("named profile {name}: {message}"));
    let selected = data
        .get("profiles")
        .and_then(toml::Value::as_table)
        .and_then(|profiles| profiles.get(name))
        .and_then(toml::Value::as_table)
        .cloned()
        .ok_or_else(|| error("profile is missing or is not a table"))?;
    const ISOLATED_SECTIONS: &[&str] = &[
        "endpoint",
        "backend",
        "translation",
        "inference",
        "completeness",
    ];
    for (section, value) in &selected {
        if !ISOLATED_SECTIONS.contains(&section.as_str()) || !value.is_table() {
            return Err(error("only endpoint, backend, translation, inference and completeness tables are supported"));
        }
    }
    for section in ISOLATED_SECTIONS {
        data.remove(*section);
    }
    data.extend(selected);
    let backend =
        generation_backend_from_toml(data).map_err(|_| error("invalid endpoint.backend"))?;
    let profile = model_profile_from_toml(data).map_err(|_| error("invalid endpoint.profile"))?;
    let general = profile.is_generic();
    let endpoint = data
        .get_mut("endpoint")
        .and_then(toml::Value::as_table_mut)
        .ok_or_else(|| error("endpoint table is required"))?;
    if endpoint
        .keys()
        .any(|key| !matches!(key.as_str(), "backend" | "model" | "profile" | "url"))
    {
        return Err(error(
            "endpoint accepts only backend, model, profile and url",
        ));
    }
    let model = endpoint
        .get("model")
        .and_then(toml::Value::as_str)
        .filter(|model| !model.is_empty() && !model.contains(char::is_whitespace))
        .ok_or_else(|| error("endpoint.model is required"))?;
    if backend == GenerationBackend::OpenAi {
        if !general || !matches!(model, "gpt-6.2-sol" | "gpt-6.2-astra") {
            return Err(error(
                "openai requires the generic model profile and gpt-6.2-sol or gpt-6.2-astra",
            ));
        }
        if endpoint
            .get("url")
            .is_some_and(|url| url.as_str() != Some(OPENAI_URL))
        {
            return Err(error("openai uses the fixed official HTTPS endpoint"));
        }
        endpoint.insert("url".into(), OPENAI_URL.into());
    } else {
        if general && backend != GenerationBackend::OpenAiCompatible {
            return Err(error("a local general profile requires openai_compatible"));
        }
        if !endpoint
            .get("url")
            .and_then(toml::Value::as_str)
            .is_some_and(local_endpoint)
        {
            return Err(error("endpoint.url must be http(s)://LOCAL_IP:PORT/v1"));
        }
    }
    let inference = data.get("inference").and_then(toml::Value::as_table);
    if inference.is_some_and(|table| {
        table
            .keys()
            .any(|key| !matches!(key.as_str(), "override" | "reasoning_effort"))
    }) {
        return Err(error(
            "inference accepts only override and reasoning_effort",
        ));
    }
    if let Some(overrides) = inference.and_then(|table| table.get("override")) {
        if !overrides.as_table().is_some_and(|table| {
            table
                .keys()
                .all(|key| GENERATION_SETTING_KEYS.contains(&key.as_str()))
        }) {
            return Err(error(
                "inference.override contains an unsupported sampling option",
            ));
        }
    }
    let effort = inference.and_then(|table| table.get("reasoning_effort"));
    if let Some(effort) = effort {
        if backend != GenerationBackend::OpenAi
            || !matches!(effort.as_str(), Some("low" | "medium" | "high"))
        {
            return Err(error(
                "reasoning_effort must be low, medium or high and requires openai",
            ));
        }
    }

    let context = data.get("backend").and_then(toml::Value::as_table);
    let translation = data.get("translation").and_then(toml::Value::as_table);
    let integer = |table: Option<&toml::Table>, key: &str| {
        table
            .and_then(|table| table.get(key))
            .and_then(toml::Value::as_integer)
    };
    let reserve = translation.and_then(|table| table.get("reasoning_reserve_tokens"));
    if backend != GenerationBackend::OpenAi && reserve.is_some() {
        return Err(error("reasoning_reserve_tokens requires openai"));
    }
    if general {
        let capacity = integer(context, "per_request_context")
            .filter(|&value| (1..=i64::from(u32::MAX)).contains(&value))
            .ok_or_else(|| error("set a positive backend.per_request_context"))?;
        let output = integer(translation, "max_output_tokens")
            .filter(|&value| (1..capacity).contains(&value))
            .ok_or_else(|| {
                error("set translation.max_output_tokens below the per-request context")
            })?;
        if backend == GenerationBackend::OpenAi {
            if output > 128_000 || capacity > 1_050_000 || capacity - output > 922_000 {
                return Err(error("input, output or context exceeds the GPT-6.2 limits"));
            }
            if let Some(value) = reserve {
                if !value
                    .as_integer()
                    .is_some_and(|value| (1..output).contains(&value))
                {
                    return Err(error(
                        "reasoning_reserve_tokens must be positive and less than max_output_tokens",
                    ));
                }
            } else if output < 2 {
                return Err(error(
                    "max_output_tokens must make room for reasoning and translation",
                ));
            }
        }
        let context = data
            .entry("backend".to_owned())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let Some(table) = context.as_table_mut() {
            table
                .entry("total_context".to_owned())
                .or_insert(toml::Value::Integer(capacity));
        }
    }
    Ok(())
}

fn local_endpoint(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    let Some(authority) = rest.strip_suffix("/v1") else {
        return false;
    };
    let Ok(address) = authority.parse::<SocketAddr>() else {
        return false;
    };
    address.port() != 0
        && matches!(scheme, "http" | "https")
        && match address.ip() {
            IpAddr::V4(ip) => {
                let [first, second, ..] = ip.octets();
                ip.is_loopback()
                    || ip.is_private()
                    || (first == 100 && (64..=127).contains(&second))
            }
            IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local(),
        }
}
