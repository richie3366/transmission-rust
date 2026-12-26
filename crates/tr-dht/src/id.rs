//! Node IDs. An ID is a path from the root of a binary tree, so bits are numbered from the start.

use tr_base::types::Sha1Digest;

pub type NodeId = Sha1Digest;

pub const ID_BITS: usize = 160;

/// Orders by distance to `target`: the smaller XOR is closer.
pub fn distance(a: &NodeId, target: &NodeId) -> NodeId {
    std::array::from_fn(|index| a[index] ^ target[index])
}

/// The position after the last bit that is set, or zero.
pub fn depth(id: &NodeId) -> usize {
    (0..ID_BITS).rev().find(|&bit| id[bit / 8] & (0x80 >> (bit % 8)) != 0).map_or(0, |bit| bit + 1)
}
