//! 真实 world 上的批量查询：逐条遍历 vs 位并行。
//!
//! 不用合成数据：用 `TritRuntime` 真的建出 53 万车道的世界投影，再从 `world()`
//! 出发做同一次查询——「哪些车道的值是 True」。
//!
//! 三个数分开报，因为它们的意义完全不同：
//! - **逐条**：当前 `world()` 的唯一用法（HashMap 遍历）
//! - **转换 + 扫描**：每次查询都把 HashMap 投影成位平面的代价
//! - **只扫描**：位平面已被增量维护时的纯查询代价
//!
//! 第三个才是位并行的真实上限，第一个是现状，第二个说明「不维护位平面就没戏」。

use std::hint::black_box;
use std::time::Instant;

use trit_core::value::Ternary;
use trit_rt::runtime::{RuntimeConfig, TritRuntime};
use trit_rt::wire::{self, Writer};

fn bench<F: FnMut() -> usize>(iters: usize, mut f: F) -> (usize, f64) {
    let mut sink = 0usize;
    let mut best = f64::INFINITY;
    for _ in 0..iters {
        let start = Instant::now();
        sink = black_box(f());
        best = best.min(start.elapsed().as_secs_f64());
    }
    (sink, best)
}

fn main() {
    let lanes = 530_000usize; // 十万 NPC + 一万弹幕 + 4 玩家的车道量级

    let mut runtime = TritRuntime::new(RuntimeConfig::default());

    // 用一次自动提交批量建世界（txn_id = 0）。
    let mut writer = Writer::new();
    writer.u64(0);
    writer.u32(lanes as u32);
    for lane in 0..lanes {
        writer.u32(lane as u32);
        // 0/1/2 = Unknown/True/False；这里让 1/3 为 True
        writer.u8(match lane % 3 {
            0 => 0,
            1 => 1,
            _ => 2,
        });
    }
    runtime
        .dispatch(wire::op::TXN_SUBMIT_BATCH, &writer.into_vec())
        .expect("建世界");

    let world = runtime.world();
    println!("真实 world：{} 个车道\n", world.len());
    println!(
        "{:>16} | {:>10} | {:>10} | {:>8}",
        "方式", "耗时", "每车道", "结果"
    );
    println!("{:->16}-+-{:->10}-+-{:->10}-+-{:->8}", "", "", "", "");

    // ---- A：逐条遍历（当前唯一用法）----
    let (count_a, secs_a) = bench(20, || {
        let mut count = 0usize;
        for (_, value) in world {
            if *value == Ternary::True {
                count += 1;
            }
        }
        count
    });
    println!(
        "{:>16} | {:>7.3} ms | {:>7.1} ns | {:>8}",
        "逐条遍历",
        secs_a * 1e3,
        secs_a / world.len() as f64 * 1e9,
        count_a
    );

    // ---- B：每次查询都转换 ----
    let (count_b, secs_b) = bench(20, || {
        let mut pairs: Vec<(u32, Ternary)> = world.iter().map(|(k, v)| (*k, *v)).collect();
        pairs.sort_unstable_by_key(|(key, _)| *key);
        let words = pairs.len().div_ceil(32);
        let mut pos = vec![0u32; words];
        for (index, (_, value)) in pairs.iter().enumerate() {
            if *value == Ternary::True {
                pos[index / 32] |= 1u32 << (index % 32);
            }
        }
        let mut count = 0usize;
        for word in &pos {
            count += word.count_ones() as usize;
        }
        count
    });
    println!(
        "{:>16} | {:>7.3} ms | {:>7.1} ns | {:>8}",
        "转换+扫描",
        secs_b * 1e3,
        secs_b / world.len() as f64 * 1e9,
        count_b
    );

    // ---- C：位平面已维护，只算扫描 ----
    // 先按真实 world 建好位平面，然后单独计时扫描部分。
    let mut pairs: Vec<(u32, Ternary)> = world.iter().map(|(k, v)| (*k, *v)).collect();
    pairs.sort_unstable_by_key(|(key, _)| *key);
    let words = pairs.len().div_ceil(32);
    let mut pos = vec![0u32; words];
    for (index, (_, value)) in pairs.iter().enumerate() {
        if *value == Ternary::True {
            pos[index / 32] |= 1u32 << (index % 32);
        }
    }
    let (count_c, secs_c) = bench(20, || {
        let mut count = 0usize;
        for word in &pos {
            count += word.count_ones() as usize;
        }
        count
    });
    println!(
        "{:>16} | {:>7.3} ms | {:>7.1} ns | {:>8}",
        "只扫描(已维护)",
        secs_c * 1e3,
        secs_c / world.len() as f64 * 1e9,
        count_c
    );

    assert_eq!(count_a, count_b, "逐条与转换+扫描结果必须一致");
    assert_eq!(count_a, count_c, "逐条与只扫描结果必须一致");

    println!(
        "\n对比：逐条 / 只扫描 = {:.1}x；转换+扫描 vs 逐条 = {:.2}x",
        secs_a / secs_c,
        secs_a / secs_b
    );
    println!("世界车道数：{}（{} 个 word，每 word 32 个 trit）", pairs.len(), words);
}
