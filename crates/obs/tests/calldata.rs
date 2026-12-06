//! Round-trip tests for the reimplemented `calldata` inline helpers.

use obs::CallData;

#[test]
fn int_float_and_bool_roundtrip() {
    let mut cd = CallData::new();
    cd.set_i64(c"count", -42);
    cd.set_f64(c"speed", 1.05);
    cd.set_bool(c"adaptive", true);

    assert_eq!(cd.get_i64(c"count"), Some(-42));
    assert_eq!(cd.get_i64(c"missing"), None);
    assert!((cd.get_f64(c"speed").unwrap() - 1.05).abs() < 1e-12);
    assert_eq!(cd.get_bool(c"adaptive"), Some(true));
}

#[test]
fn typed_getters_reject_a_different_width() {
    let mut cd = CallData::new();
    cd.set_bool(c"flag", true);
    assert_eq!(cd.get_i64(c"flag"), None);
}

#[test]
fn many_entries_survive_stack_growth() {
    let mut cd = CallData::new();
    for i in 0..64i64 {
        let name = std::ffi::CString::new(format!("field_{i}")).unwrap();
        cd.set_i64(&name, i * 3);
    }
    for i in 0..64i64 {
        let name = std::ffi::CString::new(format!("field_{i}")).unwrap();
        assert_eq!(cd.get_i64(&name), Some(i * 3));
    }
}

#[test]
fn a_fresh_calldata_is_empty() {
    let cd = CallData::new();
    assert_eq!(cd.get_i64(c"anything"), None);
    assert_eq!(cd.get_bool(c"anything"), None);
    assert_eq!(cd.get_f64(c"anything"), None);
}
