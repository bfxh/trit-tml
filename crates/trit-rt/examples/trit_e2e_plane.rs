//! 端到端账：位平面该以什么方式接入世界投影。
//!
//! 前面两个基准已经把话说到一半：
//! - `trit_match`：位并行模式匹配 64×（前提是位平面已存在）
//! - `trit_real_scan`：真实 world 上只扫描 92×，但每次临时转换慢 13×
//!
//! 把 `TritPlane` 接进 `runtime` 的实测是负结果：8.131 → 12.308 ms/tick（+51%），
//! 因为 `plane.set(key, v)` 要查一次 `index_of`，而 `world.entry(key)` 已经查过一次
//! ——**每条更新两次哈希查找**。
//!
//! 这个基准量的是修正之后的接入方式：**稠密索引合并进 world 的值**，
//! 一次 `entry` 同时拿到值和索引，位平面写入只多几条位运算。
//!
//! 三种更新路径，同一个负载（照 `stress_bench` 的真实形状：十万 NPC + 一万弹幕，
//! 20 万变化/tick，键按升序连续取）：
//!
//! | 变体 | world 存储 | 每条更新的哈希查找 |
//! |---|---|---|
//! | `scalar` | `HashMap<u32, Ternary>` | 1 次 |
//! | `sidecar` | `HashMap<u32, Ternary>` + 独立 `index_of` | **2 次**（已实测 +51%） |
//! | `merged` | `HashMap<u32, Lane{value, index}>` + 平面 | 1 次 |
//!
//! 然后再量同一批查询在三种变体下的耗时，算出**含更新开销**的端到端倍数。

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::hint::black_box;
use std::mem::size_of;
use std::time::Instant;

use trit_core::value::Ternary;

fn lane_key(kind: u32, slot: u32, field: u32) -> u32 {
    // kind 4 位 | slot 20 位 | field 8 位（与 stress_bench 同步：旧布局的 16 位
    // 槽位在十万 NPC 时撞键，名义 53 万车道实际只有 35.77 万）。
    (kind << 28) | (slot << 8) | field
}

/// 每个 NPC 5 个字段，每个弹幕 3 个（与 `stress_bench` 一致）。
fn all_lanes(npcs: u32, projectiles: u32, players: u32) -> Vec<u32> {
    let mut keys = Vec::with_capacity(((npcs + projectiles) * 5 + players * 5) as usize);
    for slot in 0..npcs {
        for field in [0x1, 0x3, 0x5, 0x6, 0x7] {
            keys.push(lane_key(1, slot, field));
        }
    }
    for slot in 0..projectiles {
        for field in [0x5, 0x6, 0x7] {
            keys.push(lane_key(2, slot, field));
        }
    }
    for slot in 0..players {
        for field in [0x1, 0x3, 0x5, 0x6, 0x7] {
            keys.push(lane_key(3, slot, field));
        }
    }
    keys
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// 双位平面：按稠密索引直接寻址，不含任何映射表。
#[derive(Default)]
struct Planes {
    pos: Vec<u64>,
    neg: Vec<u64>,
}

impl Planes {
    fn ensure(&mut self, index: u32) {
        let word = (index / 64) as usize;
        if word >= self.pos.len() {
            self.pos.resize(word + 1, 0);
            self.neg.resize(word + 1, 0);
        }
    }

    /// 调用方已持有索引，这里没有任何哈希。
    fn set(&mut self, index: u32, value: Ternary) {
        let word = (index / 64) as usize;
        let bit = 1u64 << (index % 64);
        match value {
            Ternary::True => {
                self.pos[word] |= bit;
                self.neg[word] &= !bit;
            }
            Ternary::False => {
                self.neg[word] |= bit;
                self.pos[word] &= !bit;
            }
            Ternary::Unknown => {
                self.pos[word] &= !bit;
                self.neg[word] &= !bit;
            }
        }
    }

    fn count_true(&self) -> usize {
        self.pos.iter().map(|w| w.count_ones() as usize).sum()
    }

    fn keys_true(&self, key_of: &[u32]) -> Vec<u32> {
        let mut keys = Vec::new();
        for (word_index, word) in self.pos.iter().enumerate() {
            let mut bits = *word;
            while bits != 0 {
                let offset = bits.trailing_zeros() as usize;
                keys.push(key_of[word_index * 64 + offset]);
                bits &= bits - 1;
            }
        }
        keys
    }

    fn bytes(&self) -> usize {
        (self.pos.len() + self.neg.len()) * size_of::<u64>()
    }
}

#[derive(Clone, Copy)]
struct Lane {
    value: Ternary,
    index: u32,
}

fn ms_per_tick(elapsed: f64, ticks: usize) -> f64 {
    elapsed * 1000.0 / ticks as f64
}

fn main() {
    let npcs = 100_000u32;
    let projectiles = 10_000u32;
    let changes = 200_000usize;
    let ticks = 200usize;

    let lanes = all_lanes(npcs, projectiles, 4);
    let span = lanes.len() - changes;
    let per_tick = |tick: usize| {
        let start = (tick * 31) % span.max(1);
        &lanes[start..start + changes]
    };

    println!(
        "负载：{} 个车道（{} NPC + {} 弹幕），{} 变化/tick，{} tick\n",
        lanes.len(),
        npcs,
        projectiles,
        changes,
        ticks
    );

    // ---- 变体 1：现状，HashMap<u32, Ternary> ----
    let mut scalar: HashMap<u32, Ternary> = HashMap::with_capacity(lanes.len());
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let started = Instant::now();
    for tick in 0..ticks {
        for key in per_tick(tick) {
            let value = if rng.next() & 1 == 0 {
                Ternary::True
            } else {
                Ternary::False
            };
            *scalar.entry(*key).or_insert(Ternary::Unknown) = value;
        }
    }
    let scalar_update = ms_per_tick(started.elapsed().as_secs_f64(), ticks);

    // ---- 变体 2：旁路，world + 独立 index_of（已实测 +51%） ----
    let mut sidecar: HashMap<u32, Ternary> = HashMap::with_capacity(lanes.len());
    let mut sidecar_index: HashMap<u32, u32> = HashMap::with_capacity(lanes.len());
    let mut sidecar_planes = Planes::default();
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let started = Instant::now();
    for tick in 0..ticks {
        for key in per_tick(tick) {
            let value = if rng.next() & 1 == 0 {
                Ternary::True
            } else {
                Ternary::False
            };
            *sidecar.entry(*key).or_insert(Ternary::Unknown) = value;
            // 第二次哈希查找：这就是 +51% 的来源。
            let index = match sidecar_index.get(key) {
                Some(&index) => index,
                None => {
                    let index = sidecar_index.len() as u32;
                    sidecar_index.insert(*key, index);
                    sidecar_planes.ensure(index);
                    index
                }
            };
            sidecar_planes.set(index, value);
        }
    }
    let sidecar_update = ms_per_tick(started.elapsed().as_secs_f64(), ticks);

    // ---- 变体 3：合并索引，一次 entry 同时更新值与平面 ----
    let mut merged: HashMap<u32, Lane> = HashMap::with_capacity(lanes.len());
    let mut key_of: Vec<u32> = Vec::with_capacity(lanes.len());
    let mut merged_planes = Planes::default();
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let started = Instant::now();
    for tick in 0..ticks {
        for key in per_tick(tick) {
            let value = if rng.next() & 1 == 0 {
                Ternary::True
            } else {
                Ternary::False
            };
            match merged.entry(*key) {
                Entry::Occupied(mut slot) => {
                    let lane = slot.get_mut();
                    lane.value = value;
                    merged_planes.set(lane.index, value);
                }
                Entry::Vacant(slot) => {
                    let index = key_of.len() as u32;
                    key_of.push(*key);
                    merged_planes.ensure(index);
                    merged_planes.set(index, value);
                    slot.insert(Lane { value, index });
                }
            }
        }
    }
    let merged_update = ms_per_tick(started.elapsed().as_secs_f64(), ticks);

    // ---- 查询：同一次查询「哪些车道是 True」 ----
    let (scalar_hits, scalar_query) = bench(20, || {
        scalar
            .values()
            .filter(|value| **value == Ternary::True)
            .count()
    });
    let (sidecar_hits, sidecar_query) = bench(20, || sidecar_planes.count_true());
    let (merged_hits, merged_query) = bench(20, || merged_planes.count_true());

    // 要键而不仅是计数时，位平面侧还有一次 `key_of` 间接寻址。
    let (scalar_keys_len, scalar_keys) = bench(20, || {
        scalar
            .iter()
            .filter(|(_, value)| **value == Ternary::True)
            .map(|(key, _)| *key)
            .collect::<Vec<u32>>()
            .len()
    });
    let (merged_keys_len, merged_keys) = bench(20, || {
        merged_planes.keys_true(black_box(&key_of)).len()
    });

    println!(
        "{:>10} | {:>12} | {:>10} | {:>10}",
        "变体", "更新 ms/tick", "相对现状", "每条更新"
    );
    println!("{:->10}-+-{:->12}-+-{:->10}-+-{:->10}", "", "", "", "");
    println!(
        "{:>10} | {:>12.3} | {:>10} | {:>8.1} ns",
        "scalar",
        scalar_update,
        1.0,
        scalar_update * 1e6 / (changes * ticks) as f64
    );
    println!(
        "{:>10} | {:>12.3} | {:>9.2}× | {:>8.1} ns",
        "sidecar",
        sidecar_update,
        sidecar_update / scalar_update,
        sidecar_update * 1e6 / (changes * ticks) as f64
    );
    println!(
        "{:>10} | {:>12.3} | {:>9.2}× | {:>8.1} ns",
        "merged",
        merged_update,
        merged_update / scalar_update,
        merged_update * 1e6 / (changes * ticks) as f64
    );

    println!("\n查询「哪些车道是 True」（{} 命中）", scalar_hits);
    println!(
        "{:>22} | {:>10} | {:>12}",
        "方式", "耗时 ms", "相对逐条"
    );
    println!("{:->22}-+-{:->10}-+-{:->12}", "", "", "");
    let row = |name: &str, ms: f64| {
        println!(
            "{:>22} | {:>10.4} | {:>11.1}×",
            name,
            ms,
            scalar_query / ms
        );
    };
    row("逐条遍历(计数)", scalar_query);
    row("旁路位平面(计数)", sidecar_query);
    row("合并位平面(计数)", merged_query);
    row("逐条遍历(收集键)", scalar_keys);
    row("合并位平面(收集键)", merged_keys);
    assert_eq!(scalar_hits, sidecar_hits);
    assert_eq!(scalar_hits, merged_hits);
    assert_eq!(scalar_keys_len, merged_keys_len);

    // ---- 端到端：每 tick 一次查询，把更新开销算进去 ----
    println!("\n端到端：更新 + 每 tick 一次查询（倍数 > 1 表示位平面这条路更快）");
    println!(
        "{:>20} | {:>12} | {:>12} | {:>8}",
        "场景", "scalar ms", "merged ms", "倍数"
    );
    println!("{:->20}-+-{:->12}-+-{:->12}-+-{:->8}", "", "", "", "");
    let count_scalar = scalar_update + scalar_query;
    let count_merged = merged_update + merged_query;
    let keys_scalar = scalar_update + scalar_keys;
    let keys_merged = merged_update + merged_keys;
    println!(
        "{:>20} | {:>12.3} | {:>12.3} | {:>7.2}×",
        "计数(哪些是 True)",
        count_scalar,
        count_merged,
        count_scalar / count_merged
    );
    println!(
        "{:>20} | {:>12.3} | {:>12.3} | {:>7.2}×",
        "收集键(哪些是 True)",
        keys_scalar,
        keys_merged,
        keys_scalar / keys_merged
    );

    // 更新贵了多少、查询省了多少：打平所需的每 tick 查询次数。
    let update_cost = merged_update - scalar_update;
    println!(
        "\n更新代价 +{:.3} ms/tick（merged 比 scalar 贵 {:.0}%）",
        update_cost,
        update_cost / scalar_update * 100.0
    );
    println!(
        "打平所需查询次数/tick：计数 {:.1} 次，收集键 {:.1} 次",
        update_cost / (scalar_query - merged_query),
        update_cost / (scalar_keys - merged_keys)
    );

    // ---- 内存 ----
    let scalar_bytes = scalar.len() * (size_of::<u32>() + size_of::<Ternary>() + 8);
    let merged_bytes = merged.len() * (size_of::<u32>() + size_of::<Lane>() + 8)
        + merged_planes.bytes()
        + key_of.len() * size_of::<u32>();
    println!(
        "\n内存：scalar≈{:.1} MB（HashMap 载荷估算），merged≈{:.1} MB（含平面与 key_of）",
        scalar_bytes as f64 / 1e6,
        merged_bytes as f64 / 1e6
    );
    println!("      位平面本体 {:.0} KB", merged_planes.bytes() as f64 / 1e3);

    // 防优化
    black_box(&scalar);
    black_box(&merged);
}

fn bench<F: FnMut() -> usize>(iters: usize, mut f: F) -> (usize, f64) {
    let mut sink = 0;
    let mut best = f64::INFINITY;
    for _ in 0..iters {
        let started = Instant::now();
        sink = black_box(f());
        best = best.min(started.elapsed().as_secs_f64() * 1000.0);
    }
    (sink, best)
}
