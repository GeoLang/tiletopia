use js_sys::{Function, Uint8Array};
use std::io::{Error, Read, Seek, SeekFrom};
use wasm_bindgen::prelude::*;

pub struct SlicedFile {
    read_slice: Function,
    length: u64,
    position: u64,
    block_start: u64,
    block: Vec<u8>,
}

// las::Reader takes Send and Sync readers, and wasm32-unknown-unknown has one thread
unsafe impl Send for SlicedFile {}
unsafe impl Sync for SlicedFile {}

impl SlicedFile {
    pub fn new(read_slice: Function, length: u64) -> Self {
        Self {
            read_slice,
            length,
            position: 0,
            block_start: 0,
            block: Vec::new(),
        }
    }

    fn load_block_at_position(&mut self) -> std::io::Result<()> {
        const BLOCK_BYTES: u64 = 1 << 20;
        let end = (self.position + BLOCK_BYTES).min(self.length);
        let slice = self
            .read_slice
            .call2(
                &JsValue::NULL,
                &(self.position as f64).into(),
                &(end as f64).into(),
            )
            .map_err(|error| Error::other(format!("the file could not be read: {error:?}")))?;
        self.block = Uint8Array::new(&slice).to_vec();
        self.block_start = self.position;
        Ok(())
    }
}

impl Read for SlicedFile {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.position >= self.length {
            return Ok(0);
        }
        let block_end = self.block_start + self.block.len() as u64;
        if !(self.block_start..block_end).contains(&self.position) {
            self.load_block_at_position()?;
        }
        let from = (self.position - self.block_start) as usize;
        let count = buffer.len().min(self.block.len() - from);
        buffer[..count].copy_from_slice(&self.block[from..from + count]);
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for SlicedFile {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let position = match to {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::End(distance) => self.length.checked_add_signed(distance),
            SeekFrom::Current(distance) => self.position.checked_add_signed(distance),
        };
        self.position = position.ok_or_else(|| Error::other("a seek before the file's start"))?;
        Ok(self.position)
    }
}
