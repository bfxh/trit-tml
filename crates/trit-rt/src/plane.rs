//! 世界投影的位平面旁路：把三值状态压进 pos/neg 两个位平面。
//!
//! # 为什么需要它
//!
//! `world` 是 `HashMap<u32, Ternary>`，逐条读改写没问题，但**查询只能逐条遍历**。
//! 实测（`examples/trit_real_scan`）：35 万车道逐条查 0.332 ms，而位平面扫描只要
//! 0.004 ms——**92×**。前提是位平面已经存在，每次临时转换反而要 4.45 ms。
//!
//! 所以位平面必须是**常驻结构**，随更新增量维护。
//!
//! # 代价
//!
//! 每个车道在 `index_of` 里多一次哈希查找（键 → 稠密索引）。这是真实开销，
//! 端到端收益要看「更新/查询」的比例，不能只看查询那一侧。

use std::collections::HashMap;

use trit_core::value::Ternary;

/// 位平面 + 车道键到稠密索引的映射。
#[derive(Debug, Default, Clone)]
pub struct TritPlane {
    /// 车道键 → 稠密索引（0..len）。稀疏键靠它映射到位平面的连续位置。
    index_of: HashMap<u32, u32>,
    /// 值 = True 的位
    pos: Vec<u64>,
    /// 值 = False 的位
    neg: Vec<u64>,
}

impl TritPlane {
    pub fn new() -> Self {
        Self::default()
    }

    /// 车道数。
    pub fn lanes(&self) -> usize {
        self.index_of.len()
    }

    /// 位平面占用的字节数（两平面）。
    pub fn bytes(&self) -> usize {
        (self.pos.len() + self.neg.len()) * std::mem::size_of::<u64>()
    }

    /// 写入一个车道的值，同时维护稠密索引。
    ///
    /// 新车道会分配下一个索引并按需扩容；已有车道只做位运算。
    pub fn set(&mut self, key: u32, value: Ternary) {
        let index = match self.index_of.get(&key) {
            Some(&index) => index,
            None => {
                let index = self.index_of.len() as u32;
                self.index_of.insert(key, index);
                let word = (index / 64) as usize;
                if word >= self.pos.len() {
                    self.pos.resize(word + 1, 0);
                    self.neg.resize(word + 1, 0);
                }
                index
            }
        };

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

    /// 位并行统计「值为 True」的车道数。
    ///
    /// 每个 word 一次 `popc`，64 个车道一条指令。
    pub fn count_true(&self) -> usize {
        self.pos.iter().map(|word| word.count_ones() as usize).sum()
    }

    /// 位并行统计「值为 False」的车道数。
    pub fn count_false(&self) -> usize {
        self.neg.iter().map(|word| word.count_ones() as usize).sum()
    }

    /// 位并行统计「非 Unknown」（True 或 False）的车道数。
    ///
    /// 一条 OR + `popc` 处理 64 个车道。
    pub fn count_known(&self) -> usize {
        self.pos
            .iter()
            .zip(self.neg.iter())
            .map(|(pos, neg)| (pos | neg).count_ones() as usize)
            .sum()
    }

    /// 位并行找出所有「值为 True」的车道键（按稠密索引顺序）。
    ///
    /// 只遍历置位的 bit（`trailing_zeros` 跳零），不是逐条比较。
    pub fn keys_true(&self) -> Vec<u32> {
        let mut keys = Vec::new();
        let mut key_of: Vec<u32> = vec![0; self.index_of.len()];
        for (key, index) in &self.index_of {
            key_of[*index as usize] = *key;
        }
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_and_count_matches_scalar() {
        let mut plane = TritPlane::new();
        let values = [
            (10u32, Ternary::True),
            (20, Ternary::False),
            (30, Ternary::Unknown),
            (40, Ternary::True),
            (50, Ternary::True),
        ];
        for (key, value) in values {
            plane.set(key, value);
        }
        assert_eq!(plane.lanes(), 5);
        assert_eq!(plane.count_true(), 3);
        assert_eq!(plane.count_false(), 1);
        assert_eq!(plane.count_known(), 4);
        assert_eq!(plane.bytes(), 16); // 5 个车道 → 1 个 u64 × 2 平面
    }

    #[test]
    fn overwrite_updates_plane() {
        let mut plane = TritPlane::new();
        plane.set(7, Ternary::True);
        assert_eq!(plane.count_true(), 1);
        plane.set(7, Ternary::False);
        assert_eq!(plane.count_true(), 0);
        assert_eq!(plane.count_false(), 1);
        assert_eq!(plane.lanes(), 1, "同一键重复写入不能新建车道");
        plane.set(7, Ternary::Unknown);
        assert_eq!(plane.count_known(), 0);
    }

    #[test]
    fn keys_true_lists_exactly_true_lanes() {
        let mut plane = TritPlane::new();
        plane.set(100, Ternary::True);
        plane.set(200, Ternary::False);
        plane.set(300, Ternary::True);
        let mut keys = plane.keys_true();
        keys.sort_unstable();
        assert_eq!(keys, vec![100, 300]);
    }

    #[test]
    fn grows_across_word_boundary() {
        let mut plane = TritPlane::new();
        for key in 0..130u32 {
            plane.set(key, if key % 2 == 0 { Ternary::True } else { Ternary::False });
        }
        assert_eq!(plane.lanes(), 130);
        assert_eq!(plane.count_true(), 65);
        assert_eq!(plane.bytes(), 48); // 130 车道 → 3 个 u64 × 2 平面 × 8 字节
    }
}
