//! Group equivalent media configurations without assigning meaning to their length.
use super::{BTreeMap, BTreeSet, Error, Result, VodPart, parse_part_ids};

pub(super) struct Group {
    pub label: String,
    pub seconds: f64,
    pub ids: Vec<usize>,
}

pub(super) fn group(parts: &[VodPart]) -> Vec<Group> {
    let mut configs = BTreeMap::<_, Vec<&VodPart>>::new();
    for part in parts {
        let mut formats = part
            .formats
            .iter()
            .filter(|s| !s.starts_with("subtitle"))
            .collect::<Vec<_>>();
        if formats.is_empty() {
            formats.extend(&part.formats);
        }
        formats.sort_unstable();
        formats.dedup();
        configs.entry(formats).or_default().push(part);
    }
    let mut result = Vec::new();
    for (formats, parts) in configs {
        let label = formats
            .into_iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" + ");
        let mut durations = parts
            .iter()
            .map(|p| p.seconds)
            .filter(|s| *s > 0.)
            .collect::<Vec<_>>();
        durations.sort_by(f64::total_cmp);
        let boundary = durations
            .windows(2)
            .filter(|w| w[1] >= 60. && w[1] >= 10. * w[0])
            .max_by(|a, b| (a[1] / a[0]).total_cmp(&(b[1] / b[0])))
            .map(|w| w[1]);
        for long in [false, true] {
            let selected = parts
                .iter()
                .filter(|p| boundary.is_some_and(|b| p.seconds >= b) == long);
            let ids = selected.clone().map(|p| p.id).collect::<Vec<_>>();
            if ids.is_empty() {
                continue;
            }
            let suffix = match (boundary, long) {
                (Some(_), true) => " (long)",
                (Some(_), false) => " (short)",
                _ => "",
            };
            result.push(Group {
                label: format!("{label}{suffix}"),
                seconds: selected.map(|p| p.seconds).sum(),
                ids,
            });
        }
    }
    result.sort_by_key(|g| g.ids[0]);
    result
}

pub(super) fn ranges(ids: &[usize]) -> String {
    let mut values = Vec::new();
    for run in ids.chunk_by(|a, b| a.checked_add(1) == Some(*b)) {
        let start = run[0];
        values.push(if run.len() == 1 {
            start.to_string()
        } else {
            format!("{start}-{}", run[run.len() - 1])
        });
    }
    values.join(",")
}

pub(super) fn selection(groups: &[Group], input: &str) -> Result<Vec<usize>> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let Some((action, ids)) = input
        .split_once(' ')
        .filter(|(s, _)| matches!(*s, "drop" | "keep"))
    else {
        return parse_part_ids(input);
    };
    let chosen = parse_part_ids(ids)?.into_iter().collect::<BTreeSet<_>>();
    if chosen.contains(&0) || chosen.last().is_some_and(|i| *i > groups.len()) {
        return Err(Error::config("unknown VOD group"));
    }
    Ok(groups
        .iter()
        .enumerate()
        .filter(|(i, _)| chosen.contains(&(i + 1)) == (action == "drop"))
        .flat_map(|(_, group)| group.ids.iter().copied())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect())
}
