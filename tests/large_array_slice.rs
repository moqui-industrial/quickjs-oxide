//! `Array.prototype.slice` past the 65,536 elements that a new array reserves
//! at once: the direct copy of a dense array holds every element and writes
//! none outside the copy.

use quickjs_oxide::engine::api::core::{Runtime, Value};

fn eval(program: &str) -> Value {
    Runtime::new().context().eval(program).unwrap()
}

#[test]
fn a_slice_of_a_large_dense_array_has_every_element() {
    for (length, start, end) in [
        (65_536, 0, 65_536),
        (65_537, 0, 65_537),
        (70_000, 0, 70_000),
        (70_000, 1, 70_000),
        (200_000, 3, 199_990),
    ] {
        let wrong = eval(&format!(
            "const source = [];
             for (let i = 0; i < {length}; i++) source.push(i);
             const after = [];
             for (let i = 0; i < 50; i++) after.push(new Array(500).fill('kept'));
             const copy = source.slice({start}, {end});
             let wrong = copy.length === {end} - {start} ? 0 : 1;
             for (let i = {start}; i < {end}; i++) if (copy[i - {start}] !== i) wrong++;
             for (const list of after) for (const item of list) if (item !== 'kept') wrong++;
             wrong"
        ));
        assert_eq!(wrong, Value::Int(0), "slice({start}, {end}) of {length}");
    }
}

#[test]
fn a_slice_keeps_the_holes_past_what_a_long_array_holds() {
    // Few elements under a length near the limit: the copy visits those alone.
    let found = eval(
        "const source = [1, , 3];
         source.length = 4000000000;
         const copy = source.slice(1, 3999999999);
         const past = source.slice(10);
         [copy.length, 0 in copy, copy[1], Object.keys(copy).length, past.length, Object.keys(past).length].join()",
    );
    let Value::String(found) = found else {
        panic!("not a string: {found:?}")
    };
    assert_eq!(found.to_utf8_lossy(), "3999999998,false,3,1,3999999990,0");
}
