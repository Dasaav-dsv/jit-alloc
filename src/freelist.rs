use alloc::vec::Vec;

use crate::{AlignedSize, NodeIndex, SizeType};

type Node<S> = (AlignedSize<S>, NodeIndex);

#[derive(Default, Debug)]
pub struct Freelist<S: SizeType> {
    pub nodes: Vec<PackedNode<S>>,
}

#[derive(Clone, Copy, Debug)]
pub struct PackedNode<S: SizeType>(AlignedSize<S>, PackedIndex);

#[derive(Clone, Copy, Debug)]
#[repr(Rust, packed)]
struct PackedIndex(NodeIndex);

impl<S: SizeType> Freelist<S> {
    pub const fn new() -> Self {
        Self { nodes: Vec::new() }
    }

    pub fn try_insert(&mut self, node: Node<S>) -> Result<(), Node<S>> {
        let index = self
            .nodes
            .binary_search_by_key(&node.0, |PackedNode(size, _)| *size);

        match index {
            Ok(index) => Err(unpack(self.nodes[index])),
            Err(index) => {
                self.nodes.insert(index, pack(node));
                Ok(())
            }
        }
    }

    pub fn replace(&mut self, node: Node<S>, prev: NodeIndex) {
        let Ok(index) = self
            .nodes
            .binary_search_by_key(&node.0, |PackedNode(size, _)| *size)
        else {
            return;
        };

        if node.1 == self.nodes[index].1 {
            self.nodes[index].1 = PackedIndex(prev);
        }
    }

    pub fn remove(&mut self, node: Node<S>) {
        let Ok(index) = self
            .nodes
            .binary_search_by_key(&node.0, |PackedNode(size, _)| *size)
        else {
            return;
        };

        if node.1 == self.nodes[index].1 {
            self.nodes.remove(index);
        }
    }

    pub fn adjust_replace(
        &mut self,
        (old_size, node_index): Node<S>,
        new_size: AlignedSize<S>,
        prev: NodeIndex,
    ) -> Result<(), Node<S>> {
        if old_size == new_size {
            return Ok(());
        }

        let old_index = self
            .nodes
            .binary_search_by_key(&old_size, |PackedNode(size, _)| *size);

        let new_index = self
            .nodes
            .binary_search_by_key(&new_size, |PackedNode(size, _)| *size);

        if let Ok(old_index) = old_index
            && node_index == self.nodes[old_index].1
        {
            match new_index {
                Ok(new_index) => {
                    // replace old
                    self.nodes[old_index].1 = PackedIndex(prev);
                    return Err(unpack(self.nodes[new_index]));
                }
                Err(new_index) => {
                    // replace old, insert new
                    self.nodes[old_index].1 = PackedIndex(prev);
                    self.nodes.insert(new_index, pack((new_size, node_index)));
                    return Ok(());
                }
            }
        }

        match new_index {
            Ok(new_index) => {
                // nothing
                Err(unpack(self.nodes[new_index]))
            }
            Err(new_index) => {
                // insert new
                self.nodes.insert(new_index, pack((new_size, node_index)));
                Ok(())
            }
        }
    }

    pub fn adjust_remove(
        &mut self,
        (old_size, node_index): Node<S>,
        new_size: AlignedSize<S>,
    ) -> Result<(), Node<S>> {
        if old_size == new_size {
            return Ok(());
        }

        let old_index = self
            .nodes
            .binary_search_by_key(&old_size, |PackedNode(size, _)| *size);

        let new_index = self
            .nodes
            .binary_search_by_key(&new_size, |PackedNode(size, _)| *size);

        if let Ok(old_index) = old_index
            && node_index == self.nodes[old_index].1
        {
            match new_index {
                Ok(new_index) => {
                    // remove old
                    let existing = unpack(self.nodes[new_index]);
                    self.nodes.remove(old_index);
                    return Err(existing);
                }
                Err(new_index) => {
                    // remove old, insert new
                    if old_index < new_index {
                        if old_index + 1 != new_index {
                            self.nodes.copy_within(old_index + 1..new_index, old_index);
                        }
                        self.nodes[new_index - 1] = pack((new_size, node_index));
                    } else if old_index > new_index {
                        self.nodes.copy_within(new_index..old_index, new_index + 1);
                        self.nodes[new_index] = pack((new_size, node_index));
                    } else {
                        self.nodes[new_index] = pack((new_size, node_index));
                    }

                    return Ok(());
                }
            }
        }

        match new_index {
            Ok(new_index) => {
                // nothing
                Err(unpack(self.nodes[new_index]))
            }
            Err(new_index) => {
                // insert new
                self.nodes.insert(new_index, pack((new_size, node_index)));
                Ok(())
            }
        }
    }

    pub fn first_fit(&self, size: AlignedSize<S>) -> Option<Node<S>> {
        let index = self.nodes.partition_point(|node| node.0 < size);
        self.nodes.get(index).cloned().map(unpack)
    }
}

fn pack<S: SizeType>(node: Node<S>) -> PackedNode<S> {
    PackedNode(node.0, PackedIndex(node.1))
}

fn unpack<S: SizeType>(packed: PackedNode<S>) -> Node<S> {
    (packed.0, packed.1.0)
}

impl PartialEq<NodeIndex> for PackedIndex {
    fn eq(&self, other: &NodeIndex) -> bool {
        { self.0 }.eq(other)
    }
}

impl PartialEq<PackedIndex> for NodeIndex {
    fn eq(&self, other: &PackedIndex) -> bool {
        self.eq(&{ other.0 })
    }
}
