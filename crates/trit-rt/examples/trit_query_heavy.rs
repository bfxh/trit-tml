//! 查询密集负载：每 tick 8 次多条件批量查询，位平面到底值不值。
//!
//! `trit_e2e_plane` 的结论是「每 tick 只查一次计数时，位平面净亏 10%」，
//! 打平点在 1.7 次/tick。这个基准把查询次数推到真实系统该有的量：
//!
//! **4 个子系统 × 2 次查询 = 8 次/tick**（AI 索敌 / 渲染剔除 / 物理筛选 / 网络同步）
//!
//! 而且这些查询都是**多条件**的——那才是位平面真正的强项（`trit_match` 量到的 64×）：
//! 「存活 且 被发现」「存活 且 不在冷却」「存活 且 速度有效」。
//!
//! # 两个变体
//!
//! | 变体 | 权威存储 | 查询 |
//! |---|---|---|
//! | `scalar` | `HashMap<u32, Ternary>` | 按实体槽位循环，每字段一次 `get` |
//! | `planes` | 同上（不变） | 每字段一块位平面，旁路，位运算 |
//!
//! 位平面旁路在这里**不需要额外哈希**：键 `(kind, slot, field)` 由位运算解析成
//! 稠密位位置，`set` 是直接寻址。这是 `trit_e2e_plane` 里 `merged` 之外的第三种
//! 形态——也是唯一一种不付「第二次查找」的形态。
//!
//! # 键编码（与 `stress_bench` 不同，故意的）
//!
//! `stress_bench` 用 `(kind << 28) | (slot << 12) | field`，`slot` 的 bit16 正好
//! 落到 `kind` 的 bit28 上——十万 NPC 时 `slot` 与 `slot ^ 0x10000` 撞键，
//! 名义 53 万车道实际只剩 35.77 万（丢 32.5%）。这里改成
//! `(kind << 30) | (slot << 6) | field`：1.6 千万实体无碰撞。
//!
//! # 公平性
//!
//! `scalar` 侧写的是现状最自然的写法：world 是唯一索引，按实体查 5 个字段就
//! 只能 5 次 `get`。如果真的持有实体表（`Vec<Entity>`）当然会更快，但那就绕开了
//! 世界投影——确定性回放与 C# 侧读的都必须是 world。
//!
//! 逐项计时用 best-of-20，比「8 次查询连续跑」略乐观（无相互缓存污染），
//! 好处是能看出这 8 次里究竟哪一项贡献了差距——平均值会骗人。

use std::collections::HashMap;
use std::hint::black_box;
use std::time::Instant;

use trit_core::value::Ternary;

const NPCS: u32 = 100_000;
const PROJECTILES: u32 = 10_000;
const PLAYERS: u32 = 4;
const FIELDS: usize = 5;

// 字段编号直接用 0..4：解析键时纯位运算，不需要再查一张映射表。
const F_HEALTH: u32 = 0;
const F_SPOTTED: u32 = 1;
const F_COOLING: u32 = 2;
const F_SPEED: u32 = 3;
const F_FACING: u32 = 4;

const KIND_NPC: u32 = 1;
const KIND_PROJ: u32 = 2;
const KIND_PLAYER: u32 = 3;

/// 各 kind 在位平面里的稠密起点（64 对齐，省掉区间边界的多数分支）。
const NPC_START: u32 = 0;
const PROJ_START: u32 = 131_072; // 2048 × 64
const PLAYER_START: u32 = 147_456; // 2304 × 64

fn key_of(kind: u32, slot: u32, field: u32) -> u32 {
    (kind << 30) | (slot << 6) | field
}

fn decode(key: u32) -> (u32, u32, u32) {
    (key >> 30, (key >> 6) & 0xFF_FFFF, key & 0x3F)
}

fn dense_start(kind: u32) -> u32 {
    match kind {
        KIND_NPC => NPC_START,
        KIND_PROJ => PROJ_START,
        _ => PLAYER_START,
    }
}

fn dense_index(kind: u32, slot: u32) -> u32 {
    dense_start(kind) + slot
}

fn kind_count(kind: u32) -> u32 {
    match kind {
        KIND_NPC => NPCS,
        KIND_PROJ => PROJECTILES,
        _ => PLAYERS,
    }
}

/// 反推：位位置 → `(kind, slot)`。区间只有三段，两次比较。
fn decode_dense(index: u32) -> (u32, u32) {
    if index < PROJ_START {
        (KIND_NPC, index - NPC_START)
    } else if index < PLAYER_START {
        (KIND_PROJ, index - PROJ_START)
    } else {
        (KIND_PLAYER, index - PLAYER_START)
    }
}

#[derive(Default, Clone)]
struct Planes {
    pos: Vec<u64>,
    neg: Vec<u64>,
}

impl Planes {
    fn set(&mut self, index: u32, value: Ternary) {
        let word = (index / 64) as usize;
        if word >= self.pos.len() {
            self.pos.resize(word + 1, 0);
            self.neg.resize(word + 1, 0);
        }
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

    /// 「非 Unknown」= pos | neg，等价于「任一平面置位」。
    fn known(&self) -> Planes {
        Planes {
            pos: self
                .pos
                .iter()
                .zip(&self.neg)
                .map(|(p, n)| p | n)
                .collect(),
            neg: vec![0; self.neg.len()],
        }
    }
}

/// 派生平面：常驻，不在查询路径上重建（真实系统可增量维护）。
struct Derived {
    known_speed: Planes,
    known_facing: Planes,
}

/// 区间 `[start, start+len)` 的掩码，处理首尾非对齐 word。
fn range_masks(start: u32, len: u32) -> (u64, u64) {
    let lo = if start % 64 == 0 {
        u64::MAX
    } else {
        u64::MAX << (start % 64)
    };
    let end = start + len;
    let hi = if end % 64 == 0 {
        u64::MAX
    } else {
        (1u64 << (end % 64)) - 1
    };
    (lo, hi)
}

/// 统计区间内 `a.pos & b` 的置位数（`b` 为 `None` 时只看 `a.pos`）。
fn count_and(a: &Planes, b: Option<(&Planes, bool)>, start: u32, len: u32) -> usize {
    let (lo, hi) = range_masks(start, len);
    let first = (start / 64) as usize;
    let last = ((start + len - 1) / 64) as usize;
    let mut total = 0usize;
    for word in first..=last {
        let mut bits = a.pos[word];
        if let Some((b, invert)) = b {
            bits &= if invert { b.neg[word] } else { b.pos[word] };
        }
        if word == first {
            bits &= lo;
        }
        if word == last {
            bits &= hi;
        }
        total += bits.count_ones() as usize;
    }
    total
}

/// 收集区间内 `a.pos & b` 的键。
fn keys_and(
    a: &Planes,
    b: Option<(&Planes, bool)>,
    start: u32,
    len: u32,
    field: u32,
    out: &mut Vec<u32>,
) {
    let (lo, hi) = range_masks(start, len);
    let first = (start / 64) as usize;
    let last = ((start + len - 1) / 64) as usize;
    for word in first..=last {
        let mut bits = a.pos[word];
        if let Some((b, invert)) = b {
            bits &= if invert { b.neg[word] } else { b.pos[word] };
        }
        if word == first {
            bits &= lo;
        }
        if word == last {
            bits &= hi;
        }
        while bits != 0 {
            let offset = bits.trailing_zeros();
            let index = word as u32 * 64 + offset;
            let (kind, slot) = decode_dense(index);
            out.push(key_of(kind, slot, field));
            bits &= bits - 1;
        }
    }
}

/// 收集「任意字段为 False」的车道（等价于遍历 world 找所有 False 条目）。
fn keys_any_false(fields: &[Planes; FIELDS], out: &mut Vec<u32>) {
    let words = fields.iter().map(|p| p.neg.len()).min().unwrap_or(0);
    for word in 0..words {
        let mut any = 0u64;
        for plane in fields {
            any |= plane.neg[word];
        }
        while any != 0 {
            let offset = any.trailing_zeros();
            let index = word as u32 * 64 + offset;
            let bit = 1u64 << offset;
            let (kind, slot) = decode_dense(index);
            if slot < kind_count(kind) {
                for (field, plane) in fields.iter().enumerate() {
                    if plane.neg[word] & bit != 0 {
                        out.push(key_of(kind, slot, field as u32));
                    }
                }
            }
            any &= any - 1;
        }
    }
}

// ---------------- 8 次查询：现状写法（HashMap） ----------------

fn scalar_q1(w: &HashMap<u32, Ternary>) -> usize {
    let mut n = 0;
    for slot in 0..NPCS {
        if w.get(&key_of(KIND_NPC, slot, F_HEALTH)) == Some(&Ternary::True) {
            n += 1;
        }
    }
    n
}

fn scalar_q2(w: &HashMap<u32, Ternary>) -> usize {
    let mut n = 0;
    for slot in 0..NPCS {
        if w.get(&key_of(KIND_NPC, slot, F_HEALTH)) == Some(&Ternary::True)
            && w.get(&key_of(KIND_NPC, slot, F_SPOTTED)) == Some(&Ternary::True)
        {
            n += 1;
        }
    }
    n
}

fn scalar_q3(w: &HashMap<u32, Ternary>) -> usize {
    let mut n = 0;
    for slot in 0..NPCS {
        if w.get(&key_of(KIND_NPC, slot, F_HEALTH)) == Some(&Ternary::True)
            && w.get(&key_of(KIND_NPC, slot, F_COOLING)) == Some(&Ternary::False)
        {
            n += 1;
        }
    }
    n
}

fn scalar_q4(w: &HashMap<u32, Ternary>) -> usize {
    let mut n = 0;
    for slot in 0..NPCS {
        if w.get(&key_of(KIND_NPC, slot, F_HEALTH)) == Some(&Ternary::True)
            && w.get(&key_of(KIND_NPC, slot, F_SPEED)).is_some_and(|v| *v != Ternary::Unknown)
        {
            n += 1;
        }
    }
    n
}

fn scalar_q5(w: &HashMap<u32, Ternary>) -> usize {
    let mut out = Vec::new();
    for slot in 0..NPCS {
        if w.get(&key_of(KIND_NPC, slot, F_HEALTH)) == Some(&Ternary::True)
            && w.get(&key_of(KIND_NPC, slot, F_SPOTTED)) == Some(&Ternary::True)
        {
            out.push(key_of(KIND_NPC, slot, F_SPOTTED));
        }
    }
    out.len()
}

fn scalar_q6(w: &HashMap<u32, Ternary>) -> usize {
    let mut out = Vec::new();
    for slot in 0..NPCS {
        if w.get(&key_of(KIND_NPC, slot, F_HEALTH)) == Some(&Ternary::True)
            && w.get(&key_of(KIND_NPC, slot, F_FACING)).is_some_and(|v| *v != Ternary::Unknown)
        {
            out.push(key_of(KIND_NPC, slot, F_FACING));
        }
    }
    out.len()
}

fn scalar_q7(w: &HashMap<u32, Ternary>) -> usize {
    let mut out = Vec::new();
    for slot in 0..PROJECTILES {
        if w.get(&key_of(KIND_PROJ, slot, F_COOLING)) == Some(&Ternary::True) {
            out.push(key_of(KIND_PROJ, slot, F_COOLING));
        }
    }
    out.len()
}

fn scalar_q8(w: &HashMap<u32, Ternary>) -> usize {
    w.values().filter(|v| **v == Ternary::False).count()
}

// ---------------- 8 次查询：位平面写法 ----------------

fn planes_q1(f: &[Planes; FIELDS], _d: &Derived) -> usize {
    count_and(&f[F_HEALTH as usize], None, NPC_START, NPCS)
}

fn planes_q2(f: &[Planes; FIELDS], _d: &Derived) -> usize {
    count_and(
        &f[F_HEALTH as usize],
        Some((&f[F_SPOTTED as usize], false)),
        NPC_START,
        NPCS,
    )
}

fn planes_q3(f: &[Planes; FIELDS], _d: &Derived) -> usize {
    count_and(
        &f[F_HEALTH as usize],
        Some((&f[F_COOLING as usize], true)),
        NPC_START,
        NPCS,
    )
}

fn planes_q4(f: &[Planes; FIELDS], d: &Derived) -> usize {
    count_and(
        &f[F_HEALTH as usize],
        Some((&d.known_speed, false)),
        NPC_START,
        NPCS,
    )
}

fn planes_q5(f: &[Planes; FIELDS], _d: &Derived) -> usize {
    let mut out = Vec::new();
    keys_and(
        &f[F_HEALTH as usize],
        Some((&f[F_SPOTTED as usize], false)),
        NPC_START,
        NPCS,
        F_SPOTTED,
        &mut out,
    );
    out.len()
}

fn planes_q6(f: &[Planes; FIELDS], d: &Derived) -> usize {
    let mut out = Vec::new();
    keys_and(
        &f[F_HEALTH as usize],
        Some((&d.known_facing, false)),
        NPC_START,
        NPCS,
        F_FACING,
        &mut out,
    );
    out.len()
}

fn planes_q7(f: &[Planes; FIELDS], _d: &Derived) -> usize {
    let mut out = Vec::new();
    keys_and(
        &f[F_COOLING as usize],
        None,
        PROJ_START,
        PROJECTILES,
        F_COOLING,
        &mut out,
    );
    out.len()
}

fn planes_q8(f: &[Planes; FIELDS], _d: &Derived) -> usize {
    // 只计数，与 scalar 侧 `values().filter(== False).count()` 等价。
    f.iter()
        .map(|p| p.neg.iter().map(|w| w.count_ones() as usize).sum::<usize>())
        .sum()
}

fn time_ms<F: FnMut() -> usize>(iters: usize, mut f: F) -> (usize, f64) {
    let mut sink = 0;
    let mut best = f64::INFINITY;
    for _ in 0..iters {
        let started = Instant::now();
        sink = black_box(f());
        best = best.min(started.elapsed().as_secs_f64() * 1000.0);
    }
    (sink, best)
}

fn main() {
    let changes = 200_000usize;
    let ticks = 100usize;

    let mut lanes: Vec<u32> = Vec::with_capacity(((NPCS + PROJECTILES + PLAYERS) * 5) as usize);
    for slot in 0..NPCS {
        for field in 0..FIELDS as u32 {
            lanes.push(key_of(KIND_NPC, slot, field));
        }
    }
    for slot in 0..PROJECTILES {
        for field in 0..FIELDS as u32 {
            lanes.push(key_of(KIND_PROJ, slot, field));
        }
    }
    for slot in 0..PLAYERS {
        for field in 0..FIELDS as u32 {
            lanes.push(key_of(KIND_PLAYER, slot, field));
        }
    }
    let span = lanes.len() - changes;
    let per_tick = |tick: usize| {
        // 大素数步长：变化位置散开，不是总在前段打转。
        let start = (tick * 7919) % span.max(1);
        &lanes[start..start + changes]
    };

    println!(
        "负载：{} 车道（{} NPC + {} 弹幕 + {} 玩家，每实体 {} 字段）",
        lanes.len(),
        NPCS,
        PROJECTILES,
        PLAYERS,
        FIELDS
    );
    println!("      {} 变化/tick，每 tick 8 次查询，{} tick\n", changes, ticks);

    // ---- 变体 scalar：现状 ----
    let mut scalar: HashMap<u32, Ternary> = HashMap::with_capacity(lanes.len());
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    // 计时前先把世界铺满（世界已经存在，增量只覆盖一部分）。
    for key in &lanes {
        scalar.insert(*key, next_value(&mut rng));
    }
    let started = Instant::now();
    for tick in 0..ticks {
        for key in per_tick(tick) {
            let value = next_value(&mut rng);
            *scalar.entry(*key).or_insert(Ternary::Unknown) = value;
        }
    }
    let scalar_update = ms_per_tick(started.elapsed().as_secs_f64(), ticks);

    // ---- 变体 planes：同一个世界 + 每字段一块位平面旁路 ----
    let mut world: HashMap<u32, Ternary> = HashMap::with_capacity(lanes.len());
    let mut fields: [Planes; FIELDS] = Default::default();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for key in &lanes {
        let value = next_value(&mut rng);
        world.insert(*key, value);
        let (kind, slot, field) = decode(*key);
        fields[field as usize].set(dense_index(kind, slot), value);
    }
    let started = Instant::now();
    for tick in 0..ticks {
        for key in per_tick(tick) {
            let value = next_value(&mut rng);
            *world.entry(*key).or_insert(Ternary::Unknown) = value;
            // 旁路：键 → 位位置纯位运算，没有第二次哈希。
            let (kind, slot, field) = decode(*key);
            fields[field as usize].set(dense_index(kind, slot), value);
        }
    }
    let planes_update = ms_per_tick(started.elapsed().as_secs_f64(), ticks);

    // 派生平面（常驻，不计入查询路径）
    let derived = Derived {
        known_speed: fields[F_SPEED as usize].known(),
        known_facing: fields[F_FACING as usize].known(),
    };

    let scalar_fns: [fn(&HashMap<u32, Ternary>) -> usize; 8] = [
        scalar_q1, scalar_q2, scalar_q3, scalar_q4, scalar_q5, scalar_q6, scalar_q7, scalar_q8,
    ];
    let planes_fns: [fn(&[Planes; FIELDS], &Derived) -> usize; 8] = [
        planes_q1, planes_q2, planes_q3, planes_q4, planes_q5, planes_q6, planes_q7, planes_q8,
    ];
    let names = [
        "1 AI  存活计数",
        "2 AI  存活且被发现",
        "3 AI  存活且不在冷却",
        "4 AI  存活且速度有效",
        "5 AI  索敌(要键)",
        "6 渲染 剔除(要键)",
        "7 物理 命中(要键)",
        "8 网络 脏数据(要键)",
    ];

    println!(
        "{:>22} | {:>10} | {:>8} | {:>8}",
        "查询", "scalar ms", "planes ms", "倍数"
    );
    println!("{:->22}-+-{:->10}-+-{:->8}-+-{:->8}", "", "", "", "");

    let mut scalar_query = 0.0f64;
    let mut planes_query = 0.0f64;
    let mut scalar_sink = 0usize;
    let mut planes_sink = 0usize;
    for (i, name) in names.iter().enumerate() {
        let (s_sink, s_ms) = time_ms(20, || scalar_fns[i](&scalar));
        let (p_sink, p_ms) = time_ms(20, || planes_fns[i](&fields, &derived));
        assert_eq!(
            s_sink, p_sink,
            "{name}：两个变体的结果必须一致（{s_sink} vs {p_sink}）"
        );
        scalar_sink += s_sink;
        planes_sink += p_sink;
        scalar_query += s_ms;
        planes_query += p_ms;
        println!(
            "{:>22} | {:>10.3} | {:>8.3} | {:>7.1}×",
            name,
            s_ms,
            p_ms,
            s_ms / p_ms
        );
    }
    println!("{:->22}-+-{:->10}-+-{:->8}-+-{:->8}", "", "", "", "");
    println!(
        "{:>22} | {:>10.3} | {:>8.3} | {:>7.1}×",
        "8 次合计",
        scalar_query,
        planes_query,
        scalar_query / planes_query
    );
    black_box((scalar_sink, planes_sink));

    println!("\n更新侧（每 tick {} 条变化）", changes);
    println!("  scalar  {:.3} ms/tick", scalar_update);
    println!(
        "  planes  {:.3} ms/tick（{:+.0}%，多一次位平面写）",
        planes_update,
        (planes_update / scalar_update - 1.0) * 100.0
    );

    let scalar_total = scalar_update + scalar_query;
    let planes_total = planes_update + planes_query;
    println!("\n端到端（更新 + 8 次查询/tick）");
    println!("  scalar  {:.3} ms/tick", scalar_total);
    println!("  planes  {:.3} ms/tick", planes_total);
    println!("  倍数    {:.2}×", scalar_total / planes_total);

    let words: usize = fields.iter().map(|p| p.pos.len() + p.neg.len()).sum();
    println!(
        "\n位平面内存：{} KB（{} 字段 × 2 平面），world {} 条",
        words * 8 / 1024,
        FIELDS,
        world.len()
    );
    println!(
        "打平所需查询次数/tick：{:.2} 次（按 8 次查询的平均单价算）",
        (planes_update - scalar_update) / (scalar_query - planes_query) * 8.0
    );

    black_box(&scalar);
    black_box(&world);
}

fn next_value(rng: &mut Rng) -> Ternary {
    match rng.next() % 3 {
        0 => Ternary::True,
        1 => Ternary::False,
        _ => Ternary::Unknown,
    }
}

fn ms_per_tick(elapsed: f64, ticks: usize) -> f64 {
    elapsed * 1000.0 / ticks as f64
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
