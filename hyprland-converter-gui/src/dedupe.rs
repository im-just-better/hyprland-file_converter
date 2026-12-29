//! Merging equal items on all cores.
//!
//! Vertices that are written many times in a file (the corners of STL
//! triangles, the pairs of position and normal in OBJ) become one vertex. The
//! result is the same as a single table that is filled in order: the vertices
//! are numbered in the order in which they first appear.
//!
//! The items are cut by hash into shards, one table for each shard, which
//! threads fill without waiting for each other. The items of a shard are
//! visited in file order, so the first one to arrive is the first in the file.

use rayon::prelude::*;
use std::sync::atomic::{AtomicU32, Ordering};

/// Below this many items one table is faster than shards.
const PARALLEL_FROM: usize = 1 << 16;
/// Items that one task buckets.
const CHUNK: usize = 1 << 16;
const SHARD_BITS: u32 = 6;
const SHARDS: usize = 1 << SHARD_BITS;

pub struct Merged {
    /// For every item the number of its vertex.
    pub ids: Vec<u32>,
    /// For every vertex the first item that had it.
    pub firsts: Vec<u32>,
}

/// Merges the items `0..count`, which are equal when their `key` is. `hash`
/// must mix all 64 bits well. Needs fewer than `u32::MAX` items.
pub fn first_use<K: Copy + Eq + Send + Sync>(
    count: usize,
    key: impl Fn(usize) -> K + Sync,
    hash: impl Fn(&K) -> u64 + Sync,
) -> Merged {
    first_use_from(count, PARALLEL_FROM, key, hash)
}

fn first_use_from<K: Copy + Eq + Send + Sync>(
    count: usize,
    parallel_from: usize,
    key: impl Fn(usize) -> K + Sync,
    hash: impl Fn(&K) -> u64 + Sync,
) -> Merged {
    assert!(count < u32::MAX as usize);
    if count < parallel_from {
        return sequential(count, key, hash);
    }

    // 1. Every item goes into the bucket of its shard: the part of the hash
    //    that the table does not use, and the item's number.
    let chunks = count.div_ceil(CHUNK);
    let buckets: Vec<Vec<Vec<u64>>> = (0..chunks)
        .into_par_iter()
        .map(|chunk| {
            let mut shards: Vec<Vec<u64>> = (0..SHARDS)
                .map(|_| Vec::with_capacity(CHUNK / SHARDS * 5 / 4))
                .collect();
            for item in chunk * CHUNK..((chunk + 1) * CHUNK).min(count) {
                let hash = hash(&key(item));
                let shard = (hash >> (64 - SHARD_BITS)) as usize;
                // The number plus one, so that zero can mean a free slot.
                shards[shard].push(hash << 32 | (item as u64 + 1));
            }
            shards
        })
        .collect();

    // 2. A table for each shard. `first[item]` is the earliest item that has
    //    the same key.
    let first: Vec<AtomicU32> = (0..count)
        .into_par_iter()
        .map(|_| AtomicU32::new(0))
        .collect();
    (0..SHARDS).into_par_iter().for_each(|shard| {
        let total: usize = buckets.iter().map(|chunk| chunk[shard].len()).sum();
        let size = (total * 2).next_power_of_two().max(16);
        let mask = size - 1;
        // The high half of an entry is part of the hash, the low half the
        // item's number plus one.
        let mut table = vec![0_u64; size];
        for entry in buckets.iter().flat_map(|chunk| &chunk[shard]) {
            let item = (*entry as u32 - 1) as usize;
            let tag = entry >> 32;
            let mine = key(item);
            // The shard took the top bits; the table uses the bottom ones.
            let mut slot = (tag as usize) & mask;
            loop {
                let found = table[slot];
                if found == 0 {
                    table[slot] = *entry;
                    first[item].store(item as u32, Ordering::Relaxed);
                    break;
                }
                if found >> 32 == tag {
                    let other = (found as u32 - 1) as usize;
                    if key(other) == mine {
                        first[item].store(other as u32, Ordering::Relaxed);
                        break;
                    }
                }
                slot = (slot + 1) & mask;
            }
        }
    });
    drop(buckets);

    // 3. The vertices are numbered by their first items, in order.
    let first_of = |item: usize| first[item].load(Ordering::Relaxed) as usize;
    let counts: Vec<usize> = (0..chunks)
        .into_par_iter()
        .map(|chunk| {
            (chunk * CHUNK..((chunk + 1) * CHUNK).min(count))
                .filter(|item| first_of(*item) == *item)
                .count()
        })
        .collect();
    let mut before = Vec::with_capacity(chunks);
    let mut total = 0;
    for count in &counts {
        before.push(total);
        total += count;
    }
    let mut number = vec![0_u32; count];
    let parts: Vec<Vec<u32>> = number
        .par_chunks_mut(CHUNK)
        .zip(&before)
        .enumerate()
        .map(|(chunk, (numbers, before))| {
            let mut firsts = Vec::new();
            for (at, number) in numbers.iter_mut().enumerate() {
                let item = chunk * CHUNK + at;
                if first_of(item) == item {
                    *number = (before + firsts.len()) as u32;
                    firsts.push(item as u32);
                }
            }
            firsts
        })
        .collect();
    let ids: Vec<u32> = (0..count)
        .into_par_iter()
        .map(|item| number[first_of(item)])
        .collect();
    Merged {
        ids,
        firsts: parts.concat(),
    }
}

/// One table, for few items.
fn sequential<K: Copy + Eq>(
    count: usize,
    key: impl Fn(usize) -> K,
    hash: impl Fn(&K) -> u64,
) -> Merged {
    let size = (count * 2).next_power_of_two().max(16);
    let mask = size - 1;
    let mut table = vec![0_u64; size];
    let mut ids = Vec::with_capacity(count);
    let mut firsts: Vec<u32> = Vec::new();
    for item in 0..count {
        let mine = key(item);
        let tag = hash(&mine) >> 32;
        let mut slot = (tag as usize) & mask;
        loop {
            let found = table[slot];
            if found == 0 {
                table[slot] = tag << 32 | (firsts.len() as u64 + 1);
                ids.push(firsts.len() as u32);
                firsts.push(item as u32);
                break;
            }
            if found >> 32 == tag {
                let number = found as u32 - 1;
                if key(firsts[number as usize] as usize) == mine {
                    ids.push(number);
                    break;
                }
            }
            slot = (slot + 1) & mask;
        }
    }
    Merged { ids, firsts }
}

/// A 64-bit hash of three words, whose bits are all good.
pub fn hash3(words: [u32; 3]) -> u64 {
    let [x, y, z] = words;
    let mixed = (u64::from(x) | u64::from(y) << 32).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ u64::from(z).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    finish(mixed)
}

/// A 64-bit hash of one word.
pub fn hash1(word: u64) -> u64 {
    finish(word.wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

fn finish(mut value: u64) -> u64 {
    value ^= value >> 32;
    value = value.wrapping_mul(0xD6E8_FEB8_6659_FD93);
    value ^ value >> 32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn naive(keys: &[u64]) -> (Vec<u32>, Vec<u32>) {
        let mut seen = std::collections::HashMap::new();
        let (mut ids, mut firsts) = (Vec::new(), Vec::new());
        for (item, key) in keys.iter().enumerate() {
            let number = *seen.entry(*key).or_insert_with(|| {
                firsts.push(item as u32);
                firsts.len() as u32 - 1
            });
            ids.push(number);
        }
        (ids, firsts)
    }

    #[test]
    fn parallel_and_sequential_number_in_order_of_first_use() {
        let mut seed = 99_u64;
        for (count, range) in [(0, 5), (1, 5), (10, 3), (200_000, 1000), (300_000, 250_000)] {
            let keys: Vec<u64> = (0..count)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed % range
                })
                .collect();
            let (ids, firsts) = naive(&keys);
            for from in [0, 1, usize::MAX] {
                let merged = first_use_from(count as usize, from, |i| keys[i], |k| hash1(*k));
                assert_eq!(merged.ids, ids, "{count} {from}");
                assert_eq!(merged.firsts, firsts, "{count} {from}");
            }
        }
    }

    #[test]
    fn bad_hashes_only_cost_time() {
        let keys: Vec<u64> = (0..100_000).map(|n| n % 777).collect();
        let (ids, firsts) = naive(&keys);
        let merged = first_use_from(keys.len(), 0, |i| keys[i], |_| 42);
        assert_eq!((merged.ids, merged.firsts), (ids, firsts));
    }
}
