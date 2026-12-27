#[path = "../../src/live/identity.rs"]
mod identity;
use identity::SourceIdentity;

#[test]
fn pending_segments_require_a_unique_resource_or_an_exact_source_sequence() {
    let source = |index| SourceIdentity {
        index,
        path: 1,
        template: None,
        range: (Some(0), Some(100)),
        time: None,
    };
    let pending = source(0);
    let locate = |entries: &[SourceIdentity]| pending.locate(entries.iter(), true, true);
    assert_eq!(locate(&[source(1)]), Some(0));
    assert_eq!(locate(&[source(1), source(2)]), None);
    assert_eq!(locate(&[source(0), source(1), source(2)]), Some(0));
    assert_eq!(locate(&[source(0), source(0)]), None);
    assert_eq!(
        locate(&[SourceIdentity {
            range: (Some(100), Some(100)),
            ..source(0)
        }]),
        None
    );
    assert_eq!(
        locate(&[SourceIdentity {
            path: 2,
            ..source(0)
        }]),
        None
    );
    assert_eq!(pending.locate([source(1)].iter(), true, false), None);
    let dash = SourceIdentity {
        template: Some("10".into()),
        ..source(2)
    };
    assert_eq!(dash.locate([source(2)].iter(), false, true), None);
    let timed = SourceIdentity {
        time: Some(2),
        ..source(2)
    };
    assert_eq!(
        timed.locate(
            [SourceIdentity {
                time: Some(3),
                ..source(2)
            }]
            .iter(),
            true,
            true
        ),
        None
    );
}
