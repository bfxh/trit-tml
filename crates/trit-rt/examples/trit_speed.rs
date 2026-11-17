//! 三进制到底快在哪：标量点积 vs 位并行点积。
//!
//! 两条路径来自 `third_party/trit/crates/trit-gpu`：
//! - `dot_scalar`：逐元素乘加，就是「普通实现」会写的样子
//! - `dot_words`：把 32 个 trit 打包进 pos/neg 两个 u32，用 4 次 `popc` 算完
//!
//! 同样一份三值数据、同样的结果，只差「有没有用上三进制的位并行」。
//!
//! 这个对比与渲染、与 GPU、与 C# 都无关——纯 Rust，单线程。

use std::hint::black_box;
use std::time::Instant;

use trit_gpu::{dot_scalar, dot_words};

/// 把三值数组打包成 pos/neg 双位平面（32 trit / word）。
fn pack(values: &[i32]) -> (Vec<u32>, Vec<u32>) {
    let words = values.len().div_ceil(32);
    let mut pos = vec![0u32; words];
    let mut neg = vec![0u32; words];
    for (index, &value) in values.iter().enumerate() {
        let bit = 1u32 << (index % 32);
        match value {
            1 => pos[index / 32] |= bit,
            -1 => neg[index / 32] |= bit,
            _ => {}
        }
    }
    (pos, neg)
}

fn bench<F: Fn() -> i64>(iters: usize, f: F) -> (i64, f64) {
    // 必须把结果喂给 black_box 并累加：dot_scalar / dot_words 都是纯函数，
    // 只丢弃返回值的话 LLVM 会把整次调用优化掉（实测跑出 0.000 ms）。
    let mut sink = 0i64;
    let mut best = f64::INFINITY;
    for _ in 0..iters {
        let start = Instant::now();
        sink = sink.wrapping_add(black_box(f()));
        best = best.min(start.elapsed().as_secs_f64());
    }
    (sink, best)
}

fn main() {
    println!("三值点积：标量 vs 位并行（纯 Rust，单线程）\n");
    println!("{:>12} | {:>12} | {:>12} | {:>8} | {:>10}", "元素数", "标量", "位并行", "加速比", "每元素");
    println!("{:->12}-+-{:->12}-+-{:->12}-+-{:->8}-+-{:->10}", "", "", "", "", "");

    for &n in &[65_536usize, 262_144, 1_048_576, 4_194_304] {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 33) % 3) as i32 - 1
        };
        let a: Vec<i32> = black_box((0..n).map(|_| next()).collect());
        let b: Vec<i32> = black_box((0..n).map(|_| next()).collect());

        let (a_pos, a_neg) = pack(&a);
        let (b_pos, b_neg) = pack(&b);

        let (scalar_value, scalar_secs) = bench(20, || dot_scalar(&a, &b));
        let (words_value, words_secs) = bench(20, || dot_words(&a_pos, &a_neg, &b_pos, &b_neg));

        assert_eq!(scalar_value, words_value, "两条路径结果必须一致");

        println!(
            "{:>12} | {:>9.3} ms | {:>9.3} ms | {:>7.1}x | {:>7.2} ns",
            n,
            scalar_secs * 1e3,
            words_secs * 1e3,
            scalar_secs / words_secs,
            words_secs / n as f64 * 1e9
        );
    }

    println!("\n注：位并行每 word 处理 32 个 trit，理论加速上限 32x（4 次 popc 换 32 次乘加）。");
}
