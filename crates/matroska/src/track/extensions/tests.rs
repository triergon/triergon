use super::*;
use crate::ebml_kit::element;

#[test]
fn track_extension_descriptor_bound_includes_the_active_mapping() {
    let pool = Budget::new(64 * 1024).unwrap();
    let limits = Limits {
        metadata_nodes: 2,
        ..Limits::default()
    };
    let cancel = AtomicBool::new(false);
    let unknown = element(0x41e2, b"extra");
    let mapping = element(BLOCK_ADDITION_MAPPING, &unknown);
    let two_unknown = element(BLOCK_ADDITION_MAPPING, &[unknown.clone(), unknown].concat());
    let later_mapping = [mapping.clone(), element(BLOCK_ADDITION_MAPPING, b"")].concat();
    let parse = |raw: &[u8]| -> Result<TrackExtensions> {
        let source = SharedBytes::copy_from_slice(&pool, raw).unwrap();
        let mut job = TrackExtensionsJob::new(source, limits, &pool).unwrap();
        for _ in 0..1024 {
            match job.step(&mut WorkBudget::new(1), &cancel)? {
                Step::Yield => (),
                Step::Ready(extensions) => return Ok(extensions),
                other => panic!("unexpected extension step: {other:?}"),
            }
        }
        panic!("the extension job did not finish")
    };
    let retained = parse(&mapping).unwrap();
    assert_eq!(retained.mappings().len(), 1);
    assert_eq!(retained.unknown_mapping_fields().len(), 1);
    for raw in [two_unknown, later_mapping] {
        assert_eq!(
            parse(&raw).unwrap_err(),
            Error::Policy("track mapping descriptors")
        );
    }
}
