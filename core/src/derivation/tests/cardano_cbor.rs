use super::*;
use ciborium::Value;

fn written(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    ciborium::ser::into_writer(value, &mut out).unwrap();
    out
}

/// Each item is written as ciborium writes it, its head as short as its
/// number allows on both sides of every width.
#[test]
fn every_item_has_the_shortest_head() {
    for number in [
        0,
        23,
        24,
        0xff,
        0x100,
        0xffff,
        0x1_0000,
        0xffff_ffff,
        0x1_0000_0000,
        u64::MAX,
    ] {
        assert_eq!(uint(number), written(&Value::from(number)), "{number}");
    }
    for number in [0, 23, 24, -1, -8, -24, -25, -256, -257, i64::MAX, i64::MIN] {
        assert_eq!(int(number), written(&Value::from(number)), "{number}");
    }
    for length in [0, 23, 24, 0xff, 0x100, 0xffff, 0x1_0000] {
        assert_eq!(
            bytes(&vec![7; length]),
            written(&Value::Bytes(vec![7; length])),
            "{length}"
        );
        assert_eq!(
            text(&"x".repeat(length)),
            written(&Value::Text("x".repeat(length))),
            "{length}"
        );
        let items = Value::Array(vec![Value::from(1); length]);
        assert_eq!(array(&vec![uint(1); length]), written(&items), "{length}");
        assert_eq!(
            set(&vec![uint(1); length]),
            written(&Value::Tag(258, Box::new(items))),
            "{length}"
        );
        assert_eq!(
            map(&vec![(uint(1), null()); length]),
            written(&Value::Map(vec![(Value::from(1), Value::Null); length])),
            "{length}"
        );
    }
    for value in [true, false] {
        assert_eq!(boolean(value), written(&Value::Bool(value)));
    }
}
