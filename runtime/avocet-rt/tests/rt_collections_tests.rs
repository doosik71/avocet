#![allow(unsafe_code)]

use avocet_rt::{
    AuditScope, avocet_list_drop, avocet_list_get, avocet_list_len, avocet_list_new,
    avocet_list_push, avocet_list_set, avocet_str_concat, avocet_str_contains, avocet_str_drop,
    avocet_str_eq, avocet_str_from_bool, avocet_str_from_f64, avocet_str_from_i64, avocet_str_len,
    avocet_str_new, avocet_str_starts_with, avocet_tagged_alloc, avocet_tagged_drop,
    avocet_tagged_field, avocet_tagged_new1, avocet_tagged_tag,
};

#[test]
fn perceus_heap_strings_lifecycle_concat_and_queries() {
    let scope = AuditScope::enter();
    unsafe {
        let a = avocet_str_new(b"Avocet".as_ptr(), 6);
        let b = avocet_str_new(b" Lang".as_ptr(), 5);
        let ab = avocet_str_concat(a, b);
        let expected = avocet_str_new(b"Avocet Lang".as_ptr(), 11);

        assert_eq!(avocet_str_len(a), 6);
        assert_eq!(avocet_str_len(ab), 11);
        assert_eq!(avocet_str_eq(ab, expected), 1);
        assert_eq!(avocet_str_eq(a, b), 0);
        assert_eq!(avocet_str_starts_with(ab, a), 1);
        assert_eq!(avocet_str_contains(ab, b), 1);

        let n = avocet_str_from_i64(-42);
        let f = avocet_str_from_f64(25.5);
        let t = avocet_str_from_bool(1);
        let expected_n = avocet_str_new(b"-42".as_ptr(), 3);
        let expected_f = avocet_str_new(b"25.5".as_ptr(), 4);
        let expected_t = avocet_str_new(b"true".as_ptr(), 4);

        assert_eq!(avocet_str_eq(n, expected_n), 1);
        assert_eq!(avocet_str_eq(f, expected_f), 1);
        assert_eq!(avocet_str_eq(t, expected_t), 1);

        for s in [
            a, b, ab, expected, n, f, t, expected_n, expected_f, expected_t,
        ] {
            assert!(avocet_str_drop(s));
        }
    }
    let report = scope.finish();
    assert!(report.is_clean(), "string lifecycle leaked: {report:?}");
    assert_eq!(report.allocs, 10);
    assert_eq!(report.frees, 10);
}

#[test]
fn perceus_dynamic_list_grow_index_and_drop() {
    let scope = AuditScope::enter();
    unsafe {
        let list = avocet_list_new(2);
        assert_eq!(avocet_list_len(list), 0);

        for i in 0..10_i64 {
            avocet_list_push(list, i * 10);
        }
        assert_eq!(avocet_list_len(list), 10);
        assert_eq!(avocet_list_get(list, 0), 0);
        assert_eq!(avocet_list_get(list, 7), 70);

        avocet_list_set(list, 7, 777);
        assert_eq!(avocet_list_get(list, 7), 777);

        assert!(avocet_list_drop(list));
    }
    let report = scope.finish();
    assert!(report.is_clean(), "list lifecycle leaked: {report:?}");
}

#[test]
fn tagged_union_box_layout_and_field_access() {
    let scope = AuditScope::enter();
    unsafe {
        let ok_box = avocet_tagged_new1(0, 1234);
        assert_eq!(avocet_tagged_tag(ok_box), 0);
        assert_eq!(avocet_tagged_field(ok_box, 0), 1234);

        let multi = avocet_tagged_alloc(3, 2);
        *(multi.add(8) as *mut i64) = 11;
        *(multi.add(16) as *mut i64) = 22;
        assert_eq!(avocet_tagged_tag(multi), 3);
        assert_eq!(avocet_tagged_field(multi, 0), 11);
        assert_eq!(avocet_tagged_field(multi, 1), 22);

        assert!(avocet_tagged_drop(ok_box, 1));
        assert!(avocet_tagged_drop(multi, 2));
    }
    let report = scope.finish();
    assert!(report.is_clean(), "tagged box lifecycle leaked: {report:?}");
    assert_eq!(report.allocs, 2);
    assert_eq!(report.frees, 2);
}
