//! 三进制模式匹配：逐条比较 vs 位并行。
//!
//! 场景：十万个 NPC，每个带 32 个三值字段，问「哪些 NPC 与给定模式完全一致」。
//!
//! - 逐条：N × 32 次标量比较
//! - 位并行：每个 NPC 一个 word（pos/neg 双平面），
//!   `(a_pos ^ b_pos) | (a_neg ^ b_neg) == 0` 即整字匹配 —— **2 条指令代替 32 次比较**
//!
//! 为什么匹配比点积更有优势：点积要 4 次 popc（pp/pn/np/nn 各自计数），
//! 而匹配只需要异或后判零。这是三进制在纯 CPU 上最接近理论上限的形态。

use std::hint::black_box;
use std::time::Instant;

const FIELDS: usize = 32; // 每个 NPC 的三值字段数（正好一个 word）

/// 把每个 NPC 的 32 个三值字段打包成 (pos, neg) 双平面，一个 NPC 一个 word。
fn pack_npcs(states: &[i8]) -> (Vec<u32>, Vec<u32>) {
    let npcs = states.len() / FIELDS;
    let mut pos = vec![0u32; npcs];
    let mut neg = vec![0u32; npcs];
    for npc in 0..npcs {
        for field in 0..FIELDS {
            let bit = 1u32 << field;
            match states[npc * FIELDS + field] {
                1 => pos[npc] |= bit,
                -1 => neg[npc] |= bit,
                _ => {}
            }
        }
    }
    (pos, neg)
}

fn main() {
    println!("三进制模式匹配：逐条比较 vs 位并行（纯 Rust，单线程）");
    println!("每个 NPC {} 个三值字段，模式为整字匹配\n", FIELDS);
    println!(
        "{:>10} | {:>11} | {:>11} | {:>8} | {:>9}",
        "NPC 数", "逐条", "位并行", "加速比", "每 NPC"
    );
    println!("{:->10}-+-{:->11}-+-{:->11}-+-{:->8}-+-{:->9}", "", "", "", "", "");

    for &npcs in &[10_000usize, 50_000, 100_000, 400_000] {
        // 生成状态：随机三值，其中约一半的 NPC 与模式完全一致（让匹配数量有意义）
        let mut seed = 0x1234_5678_9ABC_DEF0u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as u32
        };

        let pattern: Vec<i8> = (0..FIELDS).map(|_| (next() % 3) as i8 - 1).collect();
        let mut states = vec![0i8; npcs * FIELDS];
        for npc in 0..npcs {
            if npc % 2 == 0 {
                // 偶数号 NPC：与模式完全一致
                states[npc * FIELDS..(npc + 1) * FIELDS].copy_from_slice(&pattern);
            } else {
                // 奇数号：随机，几乎不可能整字匹配
                for field in 0..FIELDS {
                    states[npc * FIELDS + field] = (next() % 3) as i8 - 1;
                }
            }
        }
        let states = black_box(states);
        let pattern = black_box(pattern);

        let (pos, neg) = pack_npcs(&states);
        let (pat_pos, pat_neg) = pack_npcs(&pattern);

        // ---- A：逐条比较（每个 NPC 比完 32 个字段，不提前退出）----
        let mut best_scalar = f64::INFINITY;
        let mut scalar_matches = 0usize;
        for _ in 0..20 {
            let start = Instant::now();
            let mut matches = 0usize;
            for npc in 0..npcs {
                let mut differs = 0usize;
                for field in 0..FIELDS {
                    if states[npc * FIELDS + field] != pattern[field] {
                        differs += 1;
                    }
                }
                if differs == 0 {
                    matches += 1;
                }
            }
            scalar_matches = black_box(matches);
            best_scalar = best_scalar.min(start.elapsed().as_secs_f64());
        }

        // ---- B：位并行（每个 NPC 一个 word，异或或起来判零）----
        let mut best_words = f64::INFINITY;
        let mut words_matches = 0usize;
        for _ in 0..20 {
            let start = Instant::now();
            let mut matches = 0usize;
            for npc in 0..npcs {
                let diff = (pos[npc] ^ pat_pos[0]) | (neg[npc] ^ pat_neg[0]);
                if diff == 0 {
                    matches += 1;
                }
            }
            words_matches = black_box(matches);
            best_words = best_words.min(start.elapsed().as_secs_f64());
        }

        assert_eq!(
            scalar_matches, words_matches,
            "两条路径匹配数必须一致（{scalar_matches} vs {words_matches}）"
        );

        println!(
            "{:>10} | {:>8.3} ms | {:>8.3} ms | {:>7.1}x | {:>6.1} ns",
            npcs,
            best_scalar * 1e3,
            best_words * 1e3,
            best_scalar / best_words,
            best_words / npcs as f64 * 1e9
        );
    }

    println!("\n注：逐条为 32 次标量比较/个；位并行为 2 条位指令/个。理论加速上限 32x。");
}
