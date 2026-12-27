use crate::error::{Error, Result};
use crate::selection::percent_decode_lossy;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

pub(super) type Variables = BTreeMap<String, String>;

// ParserConfig clones for a single operation share only the master's definitions.
// Media definitions are rebuilt on every refresh.
#[derive(Clone, Default)]
pub(crate) struct MasterVariables(Arc<Mutex<(String, Arc<Variables>)>>);

impl std::fmt::Debug for MasterVariables {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MasterVariables(..)")
    }
}

impl MasterVariables {
    pub(super) fn set(&self, url: &str, values: Variables) -> Result<()> {
        *self.0.lock().map_err(|_| invalid())? = (url.to_owned(), Arc::new(values));
        Ok(())
    }

    pub(super) fn get(&self, url: &str) -> Result<Arc<Variables>> {
        let state = self.0.lock().map_err(|_| invalid())?;
        if url.is_empty() || state.0 == url {
            Ok(state.1.clone())
        } else {
            Ok(Arc::default())
        }
    }
}

fn invalid() -> Error {
    Error::protocol("invalid or undefined HLS variable")
}

fn substitute(
    mut text: &str,
    vars: &Variables,
    out: &mut String,
    budget: &mut usize,
) -> Result<()> {
    while let Some((before, rest)) = text.split_once("{$") {
        let (name, after) = rest.split_once('}').ok_or_else(invalid)?;
        let value = vars.get(name).ok_or_else(invalid)?;
        *budget = budget.checked_sub(value.len()).ok_or_else(invalid)?;
        out.push_str(before);
        out.push_str(value);
        text = after;
    }
    out.push_str(text);
    Ok(())
}

fn fields(attrs: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    attrs.split(move |c| {
        if c == '"' {
            quoted = !quoted;
        }
        c == ',' && !quoted
    })
}

fn define(
    attrs: &str,
    url: &str,
    parent: Option<&Variables>,
    vars: &mut Variables,
    budget: &mut usize,
) -> Result<()> {
    let mut args = BTreeMap::new();
    for field in fields(attrs) {
        let (key, value) = field.split_once('=').ok_or_else(invalid)?;
        let value = value
            .trim()
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .ok_or_else(invalid)?;
        if args.insert(key.trim(), value).is_some() {
            return Err(invalid());
        }
    }
    let (name, value) = match (
        args.get("NAME"),
        args.get("VALUE"),
        args.get("IMPORT"),
        args.get("QUERYPARAM"),
    ) {
        (Some(&name), Some(&value), None, None) => {
            let mut expanded = String::new();
            substitute(value, vars, &mut expanded, budget)?;
            (name, expanded)
        }
        (None, None, Some(&name), None) => (
            name,
            parent
                .and_then(|p| p.get(name))
                .ok_or_else(invalid)?
                .clone(),
        ),
        (None, None, None, Some(&name)) => {
            let uri = reqwest::Url::parse(url).map_err(|_| invalid())?;
            let value = uri
                .query()
                .unwrap_or_default()
                .split('&')
                .filter_map(|s| s.split_once('='))
                .find(|(k, _)| percent_decode_lossy(k) == name)
                .ok_or_else(invalid)?
                .1;
            (name, percent_decode_lossy(value))
        }
        _ => return Err(invalid()),
    };
    if name.is_empty()
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        || value.contains(['\r', '\n', '"', '\0'])
        || vars.insert(name.to_owned(), value).is_some()
    {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn expand(
    text: String,
    url: &str,
    parent: Option<&Variables>,
) -> Result<(String, Variables)> {
    let mut vars = Variables::new();
    if !text.contains("{$") && !text.contains("#EXT-X-DEFINE:") {
        return Ok((text, vars));
    }
    let mut out = String::with_capacity(text.len());
    let mut budget = 16 * 1024 * 1024;
    for line in text.lines().map(str::trim) {
        if let Some(attrs) = line.strip_prefix("#EXT-X-DEFINE:") {
            define(attrs, url, parent, &mut vars, &mut budget)?;
            continue;
        }
        if !line.starts_with('#') {
            substitute(line, &vars, &mut out, &mut budget)?;
        } else if line.starts_with("#EXT-X-")
            && line.contains("{$")
            && let Some((tag, attrs)) = line.split_once(':')
        {
            out.push_str(tag);
            out.push(':');
            for (i, field) in fields(attrs).enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if let Some((k, v)) = field.split_once('=')
                    && ["\"", "0x", "0X", "{$"]
                        .iter()
                        .any(|prefix| v.trim_start().starts_with(prefix))
                {
                    out.push_str(k);
                    out.push('=');
                    substitute(v, &vars, &mut out, &mut budget)?;
                } else {
                    out.push_str(field);
                }
            }
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    Ok((out, vars))
}
