const SUBTREE_MAGIC: &[u8; 4] = b"subt";
const SUBTREE_VERSION: u32 = 1;
const SUBTREE_ALIGNMENT: usize = 8;

pub struct OctreeAvailability {
    level_count: u32,
    bits: Vec<u8>,
    available_count: usize,
}

impl OctreeAvailability {
    pub fn new(level_count: u32) -> Self {
        Self {
            level_count,
            bits: vec![0; first_index_of_level(level_count).div_ceil(8)],
            available_count: 0,
        }
    }

    pub fn mark_available(&mut self, level: u32, [x, y, z]: [u32; 3]) {
        let index = first_index_of_level(level) + morton_index(x, y, z) as usize;
        let (byte, bit) = (index / 8, 1 << (index % 8));
        assert!(self.bits[byte] & bit == 0, "tile marked twice");
        self.bits[byte] |= bit;
        self.available_count += 1;
    }

    pub fn available_count(&self) -> usize {
        self.available_count
    }

    pub fn to_subtree(&self) -> Vec<u8> {
        let mut json = serde_json::to_vec(&serde_json::json!({
            "buffers": [{ "byteLength": self.bits.len() }],
            "bufferViews": [{ "buffer": 0, "byteOffset": 0, "byteLength": self.bits.len() }],
            "tileAvailability": { "bitstream": 0, "availableCount": self.available_count },
            "contentAvailability": [{ "bitstream": 0, "availableCount": self.available_count }],
            "childSubtreeAvailability": { "constant": 0 },
        }))
        .expect("a JSON value serialises");
        json.resize(json.len().next_multiple_of(SUBTREE_ALIGNMENT), b' ');
        let mut binary = self.bits.clone();
        binary.resize(binary.len().next_multiple_of(SUBTREE_ALIGNMENT), 0);

        let mut subtree = Vec::with_capacity(24 + json.len() + binary.len());
        subtree.extend_from_slice(SUBTREE_MAGIC);
        subtree.extend_from_slice(&SUBTREE_VERSION.to_le_bytes());
        subtree.extend_from_slice(&(json.len() as u64).to_le_bytes());
        subtree.extend_from_slice(&(binary.len() as u64).to_le_bytes());
        subtree.extend_from_slice(&json);
        subtree.extend_from_slice(&binary);
        subtree
    }

    pub fn implicit_tiling(&self, subtree_uri: &str) -> serde_json::Value {
        serde_json::json!({
            "subdivisionScheme": "OCTREE",
            "subtreeLevels": self.level_count,
            "availableLevels": self.level_count,
            "subtrees": { "uri": subtree_uri },
        })
    }
}

fn first_index_of_level(level: u32) -> usize {
    (8usize.pow(level) - 1) / 7
}

fn morton_index(x: u32, y: u32, z: u32) -> u64 {
    split_by_3(x) | (split_by_3(y) << 1) | (split_by_3(z) << 2)
}

fn split_by_3(coordinate: u32) -> u64 {
    let mut bits = u64::from(coordinate) & 0x1fffff;
    bits = (bits | (bits << 32)) & 0x1f00000000ffff;
    bits = (bits | (bits << 16)) & 0x1f0000ff0000ff;
    bits = (bits | (bits << 8)) & 0x100f00f00f00f00f;
    bits = (bits | (bits << 4)) & 0x10c30c30c30c30c3;
    (bits | (bits << 2)) & 0x1249249249249249
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subtree_has_the_binary_layout_and_bit_order_of_3d_tiles_1_1() {
        let mut availability = OctreeAvailability::new(3);
        availability.mark_available(0, [0, 0, 0]);
        availability.mark_available(1, [1, 0, 1]);
        availability.mark_available(2, [3, 0, 2]);

        let subtree = availability.to_subtree();
        let length_at =
            |offset: usize| u64::from_le_bytes(subtree[offset..offset + 8].try_into().unwrap());
        let (json_length, binary_length) = (length_at(8) as usize, length_at(16) as usize);
        assert_eq!(&subtree[..4], b"subt");
        assert_eq!(subtree[4..8], 1u32.to_le_bytes());
        assert_eq!((json_length % 8, binary_length % 8), (0, 0));
        assert_eq!(subtree.len(), 24 + json_length + binary_length);

        let json: serde_json::Value =
            serde_json::from_slice(&subtree[24..24 + json_length]).unwrap();
        assert_eq!(json["tileAvailability"]["availableCount"], 3);
        let bits = &subtree[24 + json_length..];
        let set: Vec<usize> = (0..73)
            .filter(|bit| bits[bit / 8] >> (bit % 8) & 1 == 1)
            .collect();
        // level 1 starts at bit 1 and level 2 at bit 9, x is the lowest of each three morton bits
        assert_eq!(set, [0, 1 + 0b101, 9 + 0b101_001]);
    }
}
