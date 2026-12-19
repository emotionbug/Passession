use makepad_micro_serde::{DeJson, DeRon, SerJson, SerRon};

#[test]
fn numeric_integer_bounds() {
    macro_rules! check {
        ($ty:ty) => {{
            for value in [<$ty>::MIN, <$ty>::MAX] {
                assert_eq!(<$ty>::deserialize_json(&value.serialize_json()).unwrap(), value);
                assert_eq!(<$ty>::deserialize_ron(&value.serialize_ron()).unwrap(), value);
            }
            for value in [<$ty>::MIN as i128 - 1, <$ty>::MAX as i128 + 1] {
                let input = value.to_string();
                assert!(<$ty>::deserialize_json(&input).is_err(), "{input}");
                assert!(<$ty>::deserialize_ron(&input).is_err(), "{input}");
            }
        }};
    }

    check!(i8);
    check!(i16);
    check!(i32);
    check!(i64);
    check!(u8);
    check!(u16);
    check!(u32);
    check!(u64);
    check!(usize);
}

#[test]
fn numeric_unsigned_input_does_not_wrap_to_negative_one() {
    let input = u64::MAX.to_string();
    assert!(i8::deserialize_json(&input).is_err());
    assert!(i8::deserialize_ron(&input).is_err());
    assert!(i64::deserialize_json(&input).is_err());
    assert!(i64::deserialize_ron(&input).is_err());
}

#[test]
fn numeric_tokens_preserve_adjacent_delimiters() {
    let expected = [-12.5, 0.0, 7.25];
    let json = Vec::<f64>::deserialize_json("[-12.5,0,7.25]").unwrap();
    let ron = Vec::<f64>::deserialize_ron("[-12.5,0/* zero */,7.25,]").unwrap();
    assert_eq!(json, expected);
    assert_eq!(ron, expected);
}

#[test]
fn numeric_error_position_tracks_the_whole_token_on_a_new_line() {
    let input = "[1,\n  256]";
    let json = Vec::<u8>::deserialize_json(input).unwrap_err();
    let ron = Vec::<u8>::deserialize_ron(input).unwrap_err();
    assert_eq!((json.line, json.col), (1, 6));
    assert_eq!((ron.line, ron.col), (json.line, json.col));
}
