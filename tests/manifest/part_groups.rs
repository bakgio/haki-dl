use haki_dl::{
    Error, Result,
    vod::{VodPart, parse_part_ids},
};
use std::collections::{BTreeMap, BTreeSet};
#[path = "../../src/vod/groups.rs"]
mod groups;

#[test]
fn configuration_groups_preserve_section_ids_and_only_split_clear_duration_gaps() -> Result<()> {
    let mut parts = [3., 15., 732., 30., 527., 10., 11.]
        .into_iter()
        .enumerate()
        .map(|(i, seconds)| VodPart {
            id: i + 1,
            seconds,
            formats: vec!["video avc1 720p".into(), "audio aac 2".into()],
        })
        .collect::<Vec<_>>();
    parts[0].formats.push("subtitle en".into());
    parts[5].formats[1] = "audio aac 6".into();
    parts[6].formats[0] = "video avc1 1080p".into();
    let groups = groups::group(&parts);
    assert_eq!(groups.len(), 4);
    assert_eq!(groups[0].seconds, 48.);
    assert!(groups[1].label.contains("long"));
    assert_eq!(groups::ranges(&groups[0].ids), "1-2,4");
    assert_eq!(groups::selection(&groups, "keep 2")?, [1, 2, 4, 6, 7]);
    assert_eq!(groups::selection(&groups, "drop 1,3")?, [1, 2, 4, 6]);
    assert_eq!(groups::selection(&groups, "2-3")?, [2, 3]);
    assert!(groups::selection(&groups, "drop 0").is_err());
    assert!(groups::selection(&groups, "")?.is_empty());
    parts[2].seconds = 58.;
    parts[4].seconds = 59.;
    assert_eq!(groups::group(&parts).len(), 3);
    Ok(())
}
