//! MVS copy-on-write in the runtime (`avocet_cow_record`, `avocet_cow_list`, `avocet_cow_pool`):
//! a unique object is returned as is; a shared one is copied, the copy takes its own reference
//! to each heap child, and the caller's reference to the original is released, which leaves the
//! original with its other owners.

#![allow(unsafe_code)]

use avocet_rt::{
    avocet_alloc, avocet_arena_drop, avocet_arena_insert, avocet_arena_len, avocet_arena_new,
    avocet_cow_list, avocet_cow_pool, avocet_cow_record, avocet_drop, avocet_dup,
    avocet_header_raw, avocet_is_unique, avocet_list_drop, avocet_list_get, avocet_list_len,
    avocet_list_new, avocet_list_push,
};

#[test]
fn a_unique_record_is_updated_in_place() {
    unsafe {
        let rec = avocet_alloc(16, 8);
        assert_eq!(avocet_cow_record(rec, 2, 0), rec);
        assert!(avocet_drop(rec, 16, 8));
        assert!(avocet_cow_record(std::ptr::null_mut(), 2, 0).is_null());
    }
}

#[test]
fn a_shared_record_is_copied_with_its_own_references_to_heap_children() {
    unsafe {
        let child = avocet_alloc(8, 8);
        let rec = avocet_alloc(16, 8);
        *(rec as *mut i64) = 42;
        *(rec as *mut *mut u8).add(1) = child;
        // A second owner of the record.
        avocet_dup(rec);
        assert_eq!(avocet_header_raw(rec), 1);

        let copy = avocet_cow_record(rec, 2, 0b10);
        assert_ne!(copy, rec);
        assert_eq!(*(copy as *const i64), 42);
        assert_eq!(*(copy as *const *mut u8).add(1), child);
        // The original keeps its other owner only; the child has two owners now.
        assert!(avocet_is_unique(rec));
        assert!(avocet_is_unique(copy));
        assert_eq!(avocet_header_raw(child), 1);

        // Updating the copy leaves the original unchanged.
        *(copy as *mut i64) = 7;
        assert_eq!(*(rec as *const i64), 42);

        // Releasing both records releases the child twice: the second release frees it.
        assert!(avocet_drop(rec, 16, 8));
        assert!(!avocet_drop(child, 8, 8));
        assert!(avocet_drop(copy, 16, 8));
        assert!(avocet_drop(child, 8, 8));
    }
}

#[test]
fn a_shared_list_is_copied_before_it_grows() {
    unsafe {
        let list = avocet_list_new(0);
        avocet_list_push(list, 1);
        avocet_list_push(list, 2);
        assert_eq!(avocet_cow_list(list, 0), list, "unique: no copy");

        avocet_dup(list);
        let copy = avocet_cow_list(list, 0);
        assert_ne!(copy, list);
        avocet_list_push(copy, 3);
        assert_eq!(avocet_list_len(list), 2);
        assert_eq!(avocet_list_len(copy), 3);
        assert_eq!(avocet_list_get(copy, 0), 1);
        assert!(avocet_is_unique(list));
        assert!(avocet_list_drop(list));
        assert!(avocet_list_drop(copy));
    }
}

#[test]
fn a_shared_list_of_heap_values_takes_a_reference_to_each() {
    unsafe {
        let elem = avocet_alloc(8, 8);
        let list = avocet_list_new(0);
        avocet_list_push(list, elem as i64);
        avocet_dup(list);
        let copy = avocet_cow_list(list, 1);
        assert_ne!(copy, list);
        assert_eq!(avocet_header_raw(elem), 1, "both lists own the element");
        // The lists hold the element as a raw word: release it once per list.
        assert!(avocet_list_drop(list));
        assert!(!avocet_drop(elem, 8, 8));
        assert!(avocet_list_drop(copy));
        assert!(avocet_drop(elem, 8, 8));
    }
}

#[test]
fn a_shared_pool_is_cloned_before_an_update() {
    unsafe {
        let pool = avocet_arena_new(4);
        let _ = avocet_arena_insert(pool, 5);
        assert_eq!(avocet_cow_pool(pool), pool, "unique: no copy");

        avocet_dup(pool);
        let copy = avocet_cow_pool(pool);
        assert_ne!(copy, pool);
        let _ = avocet_arena_insert(copy, 6);
        assert_eq!(avocet_arena_len(pool), 1);
        assert_eq!(avocet_arena_len(copy), 2);
        assert!(avocet_is_unique(pool));
        assert!(avocet_arena_drop(pool));
        assert!(avocet_arena_drop(copy));
    }
}
