use super::*;
use crate::ebml_kit::{element as e, uint as u};
use crate::step::ParseStep;
use std::sync::atomic::AtomicBool;
use triergon_core::WorkBudget;

mod chapters;
fn file(uid: u64, bytes: &[u8]) -> Vec<u8> {
    e(
        0x61a7,
        &[
            u(0x46ae, uid),
            e(0x466e, b"font.ttf"),
            e(0x4660, b"application/x-truetype-font"),
            e(0x465c, bytes),
        ]
        .concat(),
    )
}
fn parse(kind: u64, bytes: Vec<u8>) -> Result<Document> {
    Document::parse(kind, bytes, 4096, 32, 16 * 1024 * 1024, 8 * 1024 * 1024)
}

fn open_document(
    raw: &[u8],
    limits: build::DocumentLimits,
    source_offset: Option<u64>,
    pool: &Budget,
) -> Result<build::DocumentJob> {
    build::DocumentJob::new(
        CHAPTERS,
        SharedBytes::copy_from_slice(pool, raw)?,
        limits,
        source_offset,
        pool,
    )
}

fn finish_document(job: &mut build::DocumentJob, quantum: u64) -> Result<(SharedDocument, u64)> {
    let cancel = AtomicBool::new(false);
    let mut work = WorkBudget::new(0);
    assert!(matches!(job.step(&mut work, &cancel)?, ParseStep::Yield));
    assert_eq!(work.spent(), 0);

    let mut spent = 0;
    for _ in 0..1_000_000 {
        let mut work = WorkBudget::new(quantum);
        let step = job.step(&mut work, &cancel);
        assert!(work.spent() <= quantum);
        spent += work.spent();
        match step? {
            ParseStep::Event(document) => return Ok((document, spent)),
            ParseStep::Yield => (),
            other => panic!("bounded document source: {other:?}"),
        }
    }
    panic!("bounded document validation did not finish");
}

const CHAPTER_LIMITS: build::DocumentLimits = build::DocumentLimits {
    node_limit: 4096,
    depth_limit: 32,
    storage_limit: 64 * 1024,
    attachment_limit: 4096,
};

#[test]
fn completed_ranges_preserve_nested_opaque_and_final_empty_payloads_in_twelve_byte_nodes() {
    let opaque = e(0x4abc, &[0x91, 0x81, 42, 0, 255]);
    let inner = e(
        0x67c8,
        &[e(0x45a3, b"INNER"), e(0x4487, b"inside"), opaque.clone()].concat(),
    );
    let group = e(0x67c8, &[e(0x45a3, b"GROUP"), inner].concat());
    let last = e(0x67c8, &[e(0x45a3, b"LAST"), e(0x4487, b"")].concat());
    let source = e(0x7373, &[group, last].concat());
    let doc = parse(TAGS, source.clone()).unwrap();
    assert_eq!(size_of::<Node>(), 12);
    let root = doc.root().field(0x7373).unwrap();
    let group = root.children().next().unwrap();
    let inner = group.field(0x67c8).unwrap();
    assert_eq!(inner.field(0x4487).unwrap().raw(), b"inside");
    assert_eq!(
        inner.field(0x4abc).unwrap().raw(),
        &[0x91, 0x81, 42, 0, 255]
    );
    assert!(inner.field(0x4abc).unwrap().children().next().is_none());
    let last = root.children().last().unwrap();
    let empty = last.field(0x4487).unwrap();
    assert_eq!(empty.range(), source.len()..source.len());
    assert_eq!(empty.raw(), b"");
    assert_eq!(doc.raw(), source);
    for end in 0..source.len() {
        assert!(parse(TAGS, source[..end].to_vec()).is_err());
    }
    assert!(
        parse(
            TAGS,
            e(
                0x7373,
                &[e(0x67c8, &e(0x45a3, b"X")), vec![0x4a, 0xbc, 0xff]].concat()
            )
        )
        .is_err()
    );
}

#[test]
fn malformed_repeated_metadata_leaves_remain_in_the_tree() {
    let elements = [
        e(TIMESTAMP_SCALE, &[42]),
        e(TIMESTAMP_SCALE, &[0xff; 9]),
        e(TITLE, b"title"),
        e(TITLE, &[0xff]),
    ];
    let pool = Budget::new(64 * 1024).unwrap();
    let mut job = build::DocumentJob::new(
        INFO,
        SharedBytes::copy_from_slice(&pool, &elements.concat()).unwrap(),
        CHAPTER_LIMITS,
        None,
        &pool,
    )
    .unwrap();
    let (doc, _) = finish_document(&mut job, 1).unwrap();
    assert_eq!(
        doc.root().field(TIMESTAMP_SCALE).unwrap().uint().unwrap(),
        42
    );
    assert_eq!(doc.root().field(TITLE).unwrap().text().unwrap(), "title");
    assert_eq!(
        doc.root()
            .children()
            .map(|child| (child.id(), child.raw()))
            .collect::<Vec<_>>(),
        [
            (TIMESTAMP_SCALE, &[42][..]),
            (TIMESTAMP_SCALE, &[0xff; 9][..]),
            (TITLE, &b"title"[..]),
            (TITLE, &[0xff][..]),
        ]
    );
    for index in [1, 3] {
        assert!(matches!(
            parse(INFO, elements[index].clone()),
            Err(Error::Invalid(_))
        ));
    }
}

#[test]
fn incomplete_arena_tail_keeps_encoded_length_before_a_sibling_is_inserted() {
    let source = [e(0x7ba9, b"title"), e(0x4d80, b"muxer")].concat();
    let mut doc = parse(INFO, source).unwrap();
    let root = doc.nodes[0];
    doc.nodes.try_resize(2, root).unwrap();
    doc.nodes[0].next = 1; // actual root state before child parsing completes
    assert_eq!(doc.nodes[1].next, 2); // completed child, but not final in raw source
    let title = Element {
        doc: &doc,
        index: 1,
    };
    assert_eq!(title.raw(), b"title");
}
#[test]
fn attachments_share_one_owned_source_after_reader_owner_is_gone() {
    let d = Arc::new(parse(ATTACHMENTS, [file(1, b"font"), file(2, b"more")].concat()).unwrap());
    let files: Vec<_> = d.attachments().collect();
    let retained = d.retained_bytes();
    let clone = files[0].clone();
    drop(d);
    assert!(files[0].shares_storage_with(&files[1]));
    assert!(clone.shares_storage_with(&files[0]));
    assert_eq!(clone.data().unwrap(), b"font");
    assert_eq!(clone.uid().unwrap(), 1);
    assert_eq!(files[1].filename().unwrap(), "font.ttf");
    assert_eq!(
        files[1].media_type().unwrap(),
        "application/x-truetype-font"
    );
    assert!(retained < 4096);
}
#[test]
fn structural_attachment_node_and_depth_limits_are_independent() {
    let payload = file(1, &[0; 1024]);
    assert!(matches!(
        Document::parse(
            ATTACHMENTS,
            payload.clone(),
            4096,
            32,
            16 * 1024 * 1024,
            1023
        ),
        Err(Error::Limit {
            requested: 1024,
            maximum: 1023,
        })
    ));
    assert!(matches!(
        Document::parse(ATTACHMENTS, payload.clone(), 2, 32, 16 * 1024 * 1024, 1024),
        Err(Error::Policy("metadata nodes"))
    ));
    assert!(matches!(
        Document::parse(
            ATTACHMENTS,
            payload.clone(),
            4096,
            0,
            16 * 1024 * 1024,
            1024
        ),
        Err(Error::Policy("metadata nesting"))
    ));
    assert!(matches!(
        Document::parse(ATTACHMENTS, payload.clone(), 4096, 32, 1024, 1024),
        Err(Error::Limit { requested, maximum: 1024 })
            if requested == payload.len() + 8 * size_of::<Node>()
                + size_of::<Document>() + 2 * size_of::<usize>()
    ));
    let mut c = Catalogue::new(&Budget::new(crate::Limits::default().live_storage_bytes).unwrap());
    let limits = crate::Limits::default();
    assert!(
        c.add(ATTACHMENTS, payload.clone(), 0, None, limits)
            .is_err()
    );
    assert!(c.documents().is_empty());
    assert!(c.add(ATTACHMENTS, payload, 512, None, limits).is_ok());
    assert_eq!(c.attachment_bytes(), 1024);
}
#[test]
fn invalid_cardinality_uids_utf8_binary_and_lengths_fail() {
    for payload in [
        Vec::new(),
        e(0x61a7, &[]),
        [file(1, b"a"), file(1, b"b")].concat(),
        e(
            0x61a7,
            &[
                u(0x46ae, 0),
                e(0x466e, b"x"),
                e(0x4660, b"font"),
                e(0x465c, b""),
            ]
            .concat(),
        ),
        e(
            0x61a7,
            &[
                u(0x46ae, 1),
                e(0x466e, b"\xff"),
                e(0x4660, b"font"),
                e(0x465c, b""),
            ]
            .concat(),
        ),
        vec![0x61, 0xa7, 0xff],
        vec![0x61, 0xa7, 0x82, 0x46],
    ] {
        assert!(parse(ATTACHMENTS, payload).is_err());
    }
    let tag = e(
        0x7373,
        &e(
            0x67c8,
            &[e(0x45a3, b"X"), e(0x4487, b"text"), e(0x4485, b"bin")].concat(),
        ),
    );
    assert!(parse(TAGS, tag).is_err());
    assert!(
        parse(
            TAGS,
            e(
                0x7373,
                &e(0x67c8, &[e(0x45a3, b"X"), u(0x4484, 2)].concat())
            )
        )
        .is_err()
    );
    assert!(
        parse(
            TAGS,
            e(
                0x7373,
                &e(
                    0x67c8,
                    &[e(0x45a3, b"X"), e(0x447a, b"en\x01\0hidden")].concat()
                )
            )
        )
        .is_err()
    );
}
#[test]
fn complete_nested_source_and_defaults_remain_available() {
    let tag = e(
        0x7373,
        &[
            e(0x63c0, &e(0x68ca, &[])),
            e(
                0x67c8,
                &[
                    e(0x45a3, b"GROUP"),
                    e(0x4484, &[]),
                    e(
                        0x67c8,
                        &[e(0x45a3, b"BINARY"), e(0x4485, &[0, 255])].concat(),
                    ),
                ]
                .concat(),
            ),
        ]
        .concat(),
    );
    let d = parse(TAGS, tag.clone()).unwrap();
    assert_eq!(d.raw(), tag);
    let t = d.root().field(0x7373).unwrap();
    assert_eq!(t.field(0x63c0).unwrap().number(0x68ca).unwrap(), Some(50));
    let simple = t.field(0x67c8).unwrap();
    assert_eq!(simple.string(0x45a3).unwrap(), Some("GROUP"));
    assert_eq!(simple.number(0x4484).unwrap(), Some(1));
    assert_eq!(
        simple.field(0x67c8).unwrap().field(0x4485).unwrap().raw(),
        [0, 255]
    );
}
#[test]
fn ordered_leaf_and_nested_chapter_ranges_obey_rfc9559() {
    let atom = |id, start, end: Option<u64>, extra: Vec<u8>| {
        e(
            0xb6,
            &[
                u(0x73c4, id),
                u(0x91, start),
                end.map_or(Vec::new(), |v| u(0x92, v)),
                extra,
            ]
            .concat(),
        )
    };
    let leaf = atom(2, 10, Some(20), Vec::new());
    let parent = atom(1, 0, None, leaf);
    assert!(parse(CHAPTERS, e(0x45b9, &[u(0x45dd, 1), parent].concat())).is_ok());
    assert!(
        parse(
            CHAPTERS,
            e(
                0x45b9,
                &[u(0x45dd, 1), atom(1, 0, None, Vec::new())].concat()
            )
        )
        .is_err()
    );
    assert!(parse(CHAPTERS, e(0x45b9, &atom(1, 20, Some(10), Vec::new()))).is_err());
    assert!(
        parse(
            CHAPTERS,
            e(0x45b9, &atom(1, 10, None, atom(2, 0, None, Vec::new())))
        )
        .is_err()
    );
}

#[test]
fn cumulative_arena_limits_and_absolute_depth_remain_bounded() {
    let tag = e(
        0x7373,
        &e(0x67c8, &[e(0x45a3, b"X"), e(0x4487, b"Y")].concat()),
    );
    let mut catalogue =
        Catalogue::new(&Budget::new(crate::Limits::default().live_storage_bytes).unwrap());
    let limits = crate::Limits {
        metadata_nodes: 9,
        ..crate::Limits::default()
    };
    catalogue
        .add(TAGS, tag.clone(), 1024, None, limits)
        .unwrap();
    assert!(matches!(
        catalogue.add(TAGS, tag, 1024, None, limits),
        Err(Error::Policy(_))
    ));
    assert_eq!(catalogue.documents().len(), 1);
    let mut nested = e(0x67c8, &e(0x45a3, b"LEAF"));
    for _ in 0..100 {
        nested = e(0x67c8, &[e(0x45a3, b"PARENT"), nested].concat());
    }
    assert!(matches!(
        Document::parse(
            TAGS,
            e(0x7373, &nested),
            4096,
            usize::MAX,
            16 * 1024 * 1024,
            8 * 1024 * 1024
        ),
        Err(Error::Policy("metadata nesting"))
    ));
}

#[test]
fn info_preserves_signed_dates_and_exact_float_values() {
    let raw = [
        e(0x4461, &(-1001_i64).to_be_bytes()),
        e(0x4489, &0.1_f32.to_be_bytes()),
        e(0x7ba9, "Schloß".as_bytes()),
    ]
    .concat();
    let doc = Document::parse(INFO, raw.clone(), 4096, 32, 16 * 1024 * 1024, 0).unwrap();
    let info = doc.info().unwrap();
    assert_eq!(info.date_utc_ns().unwrap(), Some(-1001));
    assert_eq!(info.duration_ticks().unwrap(), Some(f64::from(0.1_f32)));
    assert_eq!(info.title().unwrap(), Some("Schloß"));
    assert_eq!(info.timestamp_scale_ns().unwrap(), 1_000_000);
    assert_eq!(doc.raw(), raw);
    for data in [
        e(0x4461, &[1, 2, 3]),
        e(0x4489, &f64::NAN.to_be_bytes()),
        e(0x4489, &(-1_f64).to_be_bytes()),
    ] {
        assert!(Document::parse(INFO, data, 4096, 32, 16 * 1024 * 1024, 0).is_err());
    }
}

#[test]
fn document_job_preserves_the_validated_preorder_source_catalogue_under_work_one() {
    let chapter = |uid, start, end| {
        e(
            0xb6,
            &[
                u(0x73c4, uid),
                u(0x91, start),
                u(0x92, end),
                e(0x80, &e(0x85, "épisode".as_bytes())),
                e(0x4abc, b"opaque"),
            ]
            .concat(),
        )
    };
    let raw = e(
        0x45b9,
        &[u(0x45bc, 99), chapter(1, 0, 20), chapter(2, 21, 40)].concat(),
    );
    let expected = Document::parse(CHAPTERS, raw.clone(), 4096, 32, 64 * 1024, 4096).unwrap();
    let pool = Budget::new(128 * 1024).unwrap();
    let baseline = pool.used();
    let mut job = open_document(&raw, CHAPTER_LIMITS, Some(123), &pool).unwrap();
    let (result, _) = finish_document(&mut job, 1).unwrap();
    assert_eq!(result.source_offset(), Some(123));
    assert_eq!(result.raw(), raw.as_slice());
    assert_eq!(result.node_count(), expected.node_count());
    let values = |document: &Document| {
        document
            .elements()
            .map(|element| {
                (
                    element.id(),
                    element.raw().to_vec(),
                    element.parent().map(Element::id),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(values(&result), values(&expected));
    let alias = result.clone();
    drop((result, job));
    assert_eq!(alias.kind(), CHAPTERS);
    assert!(pool.used() > baseline);
    drop(alias);
    assert_eq!(pool.used(), baseline);
}

#[test]
fn document_job_rejects_uid_reuse_ordered_missing_end_and_nested_start_range_atomically() {
    let atom = |uid, start, end: &[u8], nested: &[u8]| {
        e(
            0xb6,
            &[
                u(0x73c4, uid),
                u(0x91, start),
                end.to_vec(),
                nested.to_vec(),
            ]
            .concat(),
        )
    };
    let invalids = [
        (
            e(
                0x45b9,
                &[atom(1, 0, &[], &[]), atom(1, 1, &[], &[])].concat(),
            ),
            "duplicate metadata UID",
        ),
        (
            e(0x45b9, &[u(0x45dd, 1), atom(1, 0, &[], &[])].concat()),
            "missing metadata field",
        ),
        (
            e(
                0x45b9,
                &atom(1, 10, &u(0x92, 20), &atom(2, 9, &u(0x92, 11), &[])),
            ),
            "nested chapter time range",
        ),
    ];
    for (raw, message) in invalids {
        let pool = Budget::new(128 * 1024).unwrap();
        let mut job = open_document(&raw, CHAPTER_LIMITS, None, &pool).unwrap();
        assert!(matches!(
            finish_document(&mut job, 1),
            Err(Error::Invalid(value)) if value == message
        ));
    }
}

#[test]
fn catalogue_job_keeps_cumulative_node_limits_and_prior_document_after_rejected_commit() {
    use crate::metadata::{Catalogue, INFO, build::CatalogueJob};
    let pool = Budget::new(128 * 1024).unwrap();
    let mut catalogue = Catalogue::new(&pool);
    let limits = crate::Limits {
        metadata_nodes: 3,
        ..crate::Limits::default()
    };
    let raw = u(0x2ad7b1, 1_000_000);
    for pass in 0..2 {
        let source = SharedBytes::copy_from_slice(&pool, &raw).unwrap();
        let mut job = CatalogueJob::new(INFO, source, 4096, Some(pass), limits, &pool).unwrap();
        let mut accepted = false;
        let mut rejected = false;
        for _ in 0..100_000 {
            match job.step(
                &mut catalogue,
                &mut WorkBudget::new(1),
                &AtomicBool::new(false),
            ) {
                Ok(ParseStep::Yield) => (),
                Ok(ParseStep::Event(value)) => {
                    assert_eq!(value.structural_bytes, raw.len());
                    accepted = true;
                    break;
                }
                Err(Error::Policy("metadata nodes")) => {
                    rejected = true;
                    break;
                }
                other => panic!("catalogue transaction: {other:?}"),
            }
        }
        assert_eq!(accepted, pass == 0);
        assert_eq!(rejected, pass == 1);
        assert_eq!(catalogue.documents().len(), 1);
        assert_eq!(catalogue.documents()[0].source_offset(), Some(0));
    }
}
#[test]
fn borrowed_metadata_text_ignores_the_terminated_suffix() {
    let raw = b"value\0\xff\x01";
    assert_eq!(text(raw, true).unwrap(), "value");
    assert_eq!(text(raw, false).unwrap(), "value");
}
