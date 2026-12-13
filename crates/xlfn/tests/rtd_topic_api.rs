#![cfg(feature = "rtd")]

use xlfn::rtd::{RtdTopic, RtdTopicInput, RtdTopicParts};
use xlfn::{XlString, xl_str};

#[test]
fn borrowed_topic_inputs_accept_owned_topics_and_standard_string_collections() {
    fn accepted<Parts: RtdTopicInput + ?Sized>(_: &Parts) {}

    let topic = RtdTopic::new([xl_str!("market"), xl_str!("USD\0JPY")]).unwrap();
    accepted(&topic);
    let borrowed = [xl_str!("market"), xl_str!("USD\0JPY")];
    accepted(&borrowed);
    accepted(borrowed.as_slice());
    accepted(&borrowed.to_vec());
    let owned = [XlString::from("market"), XlString::from("USD\0JPY")];
    accepted(&owned);
    accepted(owned.as_slice());
    accepted(&owned.to_vec());
    accepted(&[&owned[0], &owned[1]]);
    accepted(&&borrowed);
}

#[test]
fn topic_parts_borrow_text_and_report_remaining_length() {
    let topic = RtdTopic::new([XlString::from("market"), XlString::from("USD\0JPY")]).unwrap();
    assert_eq!(topic.len(), 2);
    assert!(!topic.is_empty());
    assert_eq!(topic.part(0), Some(xl_str!("market")));
    assert_eq!(topic.part(1), Some(xl_str!("USD\0JPY")));
    assert_eq!(topic.part(2), None);
    assert_eq!(topic.part(usize::MAX), None);

    let mut parts: RtdTopicParts<'_> = topic.parts();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts.size_hint(), (2, Some(2)));
    let first = parts.next().unwrap();
    assert_eq!(
        first.as_utf16().as_ptr(),
        topic.part(0).unwrap().as_utf16().as_ptr()
    );
    assert_eq!(parts.len(), 1);
    assert_eq!(parts.next(), Some(xl_str!("USD\0JPY")));
    assert_eq!(parts.len(), 0);
    assert_eq!(parts.size_hint(), (0, Some(0)));
    assert_eq!(parts.next(), None);
    assert_eq!(parts.next(), None);
}

#[test]
fn cloning_topics_preserves_shared_long_text() {
    let input = XlString::from("long-topic-part".repeat(16));
    let topic = RtdTopic::single(&input).unwrap();
    let cloned = topic.clone();
    assert_eq!(topic, cloned);
    assert_eq!(topic.part(0), Some(input.as_xl_str()));
    assert_eq!(
        topic.part(0).unwrap().as_utf16().as_ptr(),
        cloned.part(0).unwrap().as_utf16().as_ptr()
    );
    assert!(topic.parts().eq(cloned.parts()));
}
