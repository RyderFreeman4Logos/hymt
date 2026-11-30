//! Admit only scalar types that the YAML value serializer can retain.

use anyhow::{anyhow, ensure, Result};
use yaml_rust2::parser::{Event, Parser};
use yaml_rust2::scanner::TScalarStyle;

pub(super) fn validate_yaml_scalars(source: &str) -> Result<()> {
    let mut parser = Parser::new_from_str(source);
    loop {
        let (event, marker) = parser.next_token().map_err(|error| {
            anyhow!(
                "invalid YAML at line {}, column {}",
                error.marker().line(),
                error.marker().col()
            )
        })?;
        let tag = match &event {
            Event::Scalar(_, _, _, tag)
            | Event::SequenceStart(_, tag)
            | Event::MappingStart(_, tag) => tag.as_ref(),
            Event::StreamEnd => return Ok(()),
            _ => None,
        };
        ensure!(
            tag.is_none_or(|tag| tag.handle == "!" && !tag.suffix.is_empty()),
            "cannot preserve explicit YAML type tag at line {}, column {}",
            marker.line(),
            marker.col()
        );
        if let Event::Scalar(text, TScalarStyle::Plain, _, _) = event {
            ensure!(
                !is_out_of_range_integer(&text),
                "YAML integer is out of range at line {}, column {}",
                marker.line(),
                marker.col()
            );
        }
    }
}

fn is_out_of_range_integer(text: &str) -> bool {
    let negative = text.starts_with('-');
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (digits, radix) = if let Some(digits) = unsigned.strip_prefix("0x") {
        (digits, 16)
    } else if let Some(digits) = unsigned.strip_prefix("0o") {
        (digits, 8)
    } else if let Some(digits) = unsigned.strip_prefix("0b") {
        (digits, 2)
    } else {
        (unsigned, 10)
    };
    // serde_yaml resolves multi-digit decimal tokens with leading zeros as text.
    if radix == 10 && digits.len() > 1 && digits.starts_with('0') {
        return false;
    }
    !digits.is_empty()
        && digits.chars().all(|digit| digit.is_digit(radix))
        && u64::from_str_radix(digits, radix)
            .map_or(true, |magnitude| negative && magnitude > (1 << 63))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yaml_input_refuses_lossy_scalars_before_translation() {
        for unsupported in [
            "payload: !!binary SGVsbG8=",
            "timestamp: !!timestamp 2026-12-01",
            "payload: !<tag:example.org,2026:opaque> value",
            "payload: 1000000000000000000000000000000000000001",
            "payload: 0x10000000000000000",
            "payload: -9223372036854775809",
        ] {
            let input = format!("title: Translate this title\n{unsupported}\n");
            assert!(validate_yaml_scalars(&input).is_err(), "{unsupported}");
        }
        let input = concat!(
            "title: !message Translate this title\n",
            "examples: [\"!!binary\", \"1000000000000000000000000000000000000001\"]\n",
            "bounds: [-9223372036854775808, 18446744073709551615]\n",
            "account: 0123456789012345678901234\n",
            "quoted: '0123456789012345678901234'\n",
        );
        validate_yaml_scalars(input).unwrap();
        let parsed: serde_yaml::Value = serde_yaml::from_str(input).unwrap();
        assert_eq!(
            parsed["account"].as_str(),
            Some("0123456789012345678901234")
        );
        assert_eq!(parsed["account"], parsed["quoted"]);
    }
}
