use crate::error::{Error, Result};

pub(crate) fn hls_attribute(line: &str, key: &str) -> Result<Option<String>> {
    let line = line.trim();
    if key.is_empty() {
        let start = line.find(':').map_or(0, |index| index.saturating_add(1));
        return Ok(line.get(start..).map(str::to_string));
    }

    let attributes = if line.starts_with('#') {
        line.split_once(':').map_or(line, |(_, attrs)| attrs)
    } else {
        line
    };
    // A quoted URI or codec list can contain commas and attribute-like text.
    let mut quoted = false;
    for field in attributes.split(|c| {
        if c == '"' {
            quoted = !quoted;
        }
        c == ',' && !quoted
    }) {
        let Some((name, value)) = field.split_once('=') else {
            continue;
        };
        if name.trim() != key {
            continue;
        }
        let value = value.trim();
        let value = match value.strip_prefix('"') {
            Some(inner) => inner
                .strip_suffix('"')
                .ok_or_else(|| Error::protocol(format!("{key} attribute is invalid")))?,
            None => value,
        };
        return Ok(Some(value.to_string()));
    }
    Ok(None)
}

pub(crate) fn non_empty_hls_attribute(line: &str, key: &str) -> Result<Option<String>> {
    Ok(hls_attribute(line, key)?.filter(|value| !value.is_empty()))
}
