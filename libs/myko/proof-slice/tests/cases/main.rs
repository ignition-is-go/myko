//! The cases of the proof slice. One test for each case, named after
//! it, with the case's "must show" text as its doc line.
//!
//! A case that this build cannot pass is ignored, and its reason names the
//! unit of work it waits for. Its body is the whole case all the same. Run it
//! with `--ignored` and it fails at the first verb that unit has to supply.

// NOTE(ts): a case body is the whole case, with its controls and its second run.
#![allow(clippy::panic_in_result_fn, clippy::too_many_lines)]

mod authority;
mod chain;
mod replay;
mod versions;
mod voting;
mod work;

/// Every order of `count` items, by Heap's algorithm.
fn every_order(count: usize) -> Vec<Vec<usize>> {
    fn permute(k: usize, items: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
        if k <= 1 {
            out.push(items.clone());
            return;
        }
        let last = k.saturating_sub(1);
        for i in 0..k {
            permute(last, items, out);
            if i < last {
                let swap = if k.is_multiple_of(2) { i } else { 0 };
                items.swap(swap, last);
            }
        }
    }
    let mut items: Vec<usize> = (0..count).collect();
    let mut out = Vec::new();
    permute(count, &mut items, &mut out);
    out
}
