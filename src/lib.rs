use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

pub type Hash = [u8; 32];

const CHUNK_SIZE: usize = 64 * 1024; // 64 KB

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    File(Arc<ChunkedFile>),
    Dir(Arc<Dir>),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChunkedFile {
    pub size: usize,
    pub chunks: Vec<Arc<Vec<u8>>>,
    pub cached_hash: OnceLock<Hash>,
}

impl ChunkedFile {
    pub fn with_data(data: &[u8]) -> Self {
        let chunks = data
            .chunks(CHUNK_SIZE)
            .map(|chunk| Arc::new(chunk.to_vec()))
            .collect();

        Self {
            size: data.len(),
            chunks,
            cached_hash: OnceLock::new(),
        }
    }

    pub fn read_all(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(self.size);

        for chunk in &self.chunks {
            let remaining = self.size - buf.len();
            let take = chunk.len().min(remaining);
            buf.extend_from_slice(&chunk[..take]);
        }

        buf
    }

    pub fn read_at(&self, offset: usize, buf: &mut [u8]) -> usize {
        if buf.is_empty() || offset > self.size {
            return 0;
        }

        // Clamp read length so we never read past the logical EOF (`self.file`)
        let max_readable = (self.size - offset).min(buf.len());
        let mut read = 0;

        while read < max_readable {
            let cursor = offset + read;
            let chunk_idx = cursor / CHUNK_SIZE;
            let byte_idx = cursor % CHUNK_SIZE;

            let chunk = &self.chunks[chunk_idx];
            let chunk_avail = chunk.len() - byte_idx;
            let bytes_rem = max_readable - read;
            let copy_len = bytes_rem.min(chunk_avail);

            buf[read..(read + copy_len)].copy_from_slice(&chunk[byte_idx..(byte_idx + copy_len)]);

            read += copy_len;
        }

        read
    }

    pub fn write_at(&mut self, offset: usize, data: &[u8]) -> usize {
        if data.is_empty() {
            return 0;
        }

        let total_size = offset + data.len();
        if total_size > self.size {
            self.grow_chunks(total_size);
        }

        // Copy `data` across one or more 64KB chunks using CoW
        let mut written = 0;
        while written < data.len() {
            let cursor = offset + written;
            let chunk_idx = cursor / CHUNK_SIZE;
            let byte_idx = cursor % CHUNK_SIZE;
            let chunk_avail = CHUNK_SIZE - byte_idx;
            let bytes_rem = data.len() - written;
            let copy_len = bytes_rem.min(chunk_avail);

            // CoW: clone ONLY this 64 KB chunk if shared with a prior commit
            let chunk = Arc::make_mut(&mut self.chunks[chunk_idx]);
            chunk[byte_idx..(byte_idx + copy_len)]
                .copy_from_slice(&data[written..(written + copy_len)]);

            written += copy_len;
        }

        self.cached_hash = OnceLock::new();
        written
    }

    fn grow_chunks(&mut self, new_size: usize) {
        // Ensure enough chunks exist to cover `new_size`
        let required_chunks = new_size.div_ceil(CHUNK_SIZE);
        if self.chunks.len() < required_chunks {
            // If the previous chunk is shorter than CHUNK_SIZE, pad it with zero first
            if let Some(last) = self.chunks.last_mut()
                && last.len() < CHUNK_SIZE
            {
                Arc::make_mut(last).resize(CHUNK_SIZE, 0);
            }

            // Fill any completely skipped intermediate chunk with full zero blocks
            while self.chunks.len() + 1 < required_chunks {
                self.chunks.push(Arc::new(vec![0; CHUNK_SIZE]));
            }
        }

        // Ensure the final chunk has enough bytes to hold up to `end`
        let last_idx = required_chunks - 1;
        let needed_in_last = if new_size.is_multiple_of(CHUNK_SIZE) {
            CHUNK_SIZE
        } else {
            new_size % CHUNK_SIZE
        };

        if self.chunks.len() < required_chunks {
            // Allocate the brand new final chunk with only the exact bytes needed
            self.chunks.push(Arc::new(vec![0; needed_in_last]));
        } else if self.chunks[last_idx].len() < needed_in_last {
            // Grow the existing final chunk in place (or via CoW) without shrinking it
            Arc::make_mut(&mut self.chunks[last_idx]).resize(needed_in_last, 0);
        }

        self.size = new_size;
    }

    pub fn hash(&self) -> Hash {
        *self.cached_hash.get_or_init(|| {
            let mut hasher = blake3::Hasher::new();
            hasher.update(b"FILE_NODE");
            hasher.update(&(self.size as u64).to_le_bytes());

            for chunk in &self.chunks {
                hasher.update(chunk);
            }

            *hasher.finalize().as_bytes()
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Dir {
    pub entries: BTreeMap<String, Node>,
    pub cached_hash: OnceLock<Hash>,
}

impl Dir {
    pub fn hash(&self) -> Hash {
        *self.cached_hash.get_or_init(|| {
            let mut hasher = blake3::Hasher::new();
            hasher.update(b"DIR_NODE");

            for (name, node) in &self.entries {
                match node {
                    Node::Dir(subdir) => {
                        hasher.update(&[0x01]);
                        hasher.update(&(name.len() as u64).to_le_bytes());
                        hasher.update(name.as_bytes());
                        hasher.update(&subdir.hash());
                    }
                    Node::File(file) => {
                        hasher.update(&[0x02]);
                        hasher.update(&(name.len() as u64).to_le_bytes());
                        hasher.update(name.as_bytes());
                        hasher.update(&file.hash());
                    }
                }
            }

            *hasher.finalize().as_bytes()
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct CowVfs {
    pub root: Arc<Dir>,
}

impl CowVfs {
    pub fn new() -> Self {
        CowVfs::default()
    }

    pub fn snapshot(&self) -> Arc<Dir> {
        self.root.clone()
    }

    pub fn checkout(&mut self, saved_root: Arc<Dir>) {
        self.root = saved_root
    }

    pub fn make_dir(&mut self, path: &str) -> Result<(), &'static str> {
        let parts = parse_path(path)?;

        let mut node = Arc::make_mut(&mut self.root);
        for part in parts {
            let entry = node
                .entries
                .entry(part.to_string())
                .or_insert_with(|| Node::Dir(Arc::new(Dir::default())));

            match entry {
                Node::Dir(dir) => node = Arc::make_mut(dir),
                Node::File(_) => return Err("Path segment is a file"),
            }
        }

        Ok(())
    }

    pub fn read_file(&self, path: &str) -> Result<Vec<u8>, &'static str> {
        let parts = parse_path(path)?;
        let (file_name, dir_parts) = parts.split_last().ok_or("Cannot read root as file")?;

        let mut node = &self.root;
        for part in dir_parts {
            match node.entries.get(*part) {
                Some(Node::Dir(dir)) => node = dir,
                Some(Node::File(_)) => return Err("Not a directory"),
                None => return Err("Directory not found"),
            }
        }

        match node.entries.get(*file_name) {
            Some(Node::File(file)) => Ok(file.read_all()),
            Some(Node::Dir(_)) => Err("Is a directory"),
            None => Err("File not found"),
        }
    }

    pub fn write_file(&mut self, path: &str, data: Vec<u8>) -> Result<(), &'static str> {
        let parts = parse_path(path)?;
        let (file_name, dir_parts) = parts.split_last().ok_or("Cannot write to root")?;

        let mut node = Arc::make_mut(&mut self.root);
        node.cached_hash = OnceLock::new();

        for part in dir_parts {
            let entry = node
                .entries
                .entry(part.to_string())
                .or_insert_with(|| Node::Dir(Arc::new(Dir::default())));

            match entry {
                Node::Dir(dir) => {
                    node = Arc::make_mut(dir);
                    node.cached_hash = OnceLock::new();
                }
                Node::File(_) => return Err("Parent is a file"),
            }
        }

        node.entries.insert(
            file_name.to_string(),
            Node::File(Arc::new(ChunkedFile::with_data(&data))),
        );

        Ok(())
    }

    pub fn remove(&mut self, path: &str) -> Result<(), &'static str> {
        let parts = parse_path(path)?;
        let (target_name, dir_parts) = parts.split_last().ok_or("Cannot remove root node")?;

        let mut node = Arc::make_mut(&mut self.root);
        for part in dir_parts {
            match node.entries.get_mut(*part) {
                Some(Node::Dir(dir)) => node = Arc::make_mut(dir),
                Some(Node::File(_)) => return Err("Not a directory"),
                None => return Err("Directory not found"),
            }
        }

        node.entries.remove(*target_name).ok_or("Entry not found")?;

        Ok(())
    }
}

fn parse_path(path: &str) -> Result<Vec<&str>, &'static str> {
    let mut parts = Vec::new();
    for segment in path.split("/") {
        match segment {
            "" | "." => continue,
            ".." => {
                if parts.pop().is_none() {
                    return Err("Escape from root");
                }
            }
            name => parts.push(name),
        }
    }
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_isolation_and_revert() {
        let mut vfs = CowVfs::new();
        vfs.write_file("/workspace/app.py", b"print('v1')".to_vec())
            .unwrap();
        vfs.write_file("/workspace/readme.md", b"# Hello".to_vec())
            .unwrap();

        // Take commit 1 snapshot
        let commit_1 = vfs.snapshot();
        let hash_1 = commit_1.hash();

        vfs.write_file("/workspace/app.py", b"print('v2')".to_vec())
            .unwrap();
        vfs.remove("/workspace/readme.md").unwrap();

        assert_eq!(vfs.read_file("/workspace/app.py").unwrap(), b"print('v2')");
        assert!(vfs.read_file("/workspace/readme.md").is_err());

        // Verify commit 1 snapshot is untouched (CoW isolation)
        let snap_view = CowVfs {
            root: commit_1.clone(),
        };
        assert_eq!(
            snap_view.read_file("/workspace/app.py").unwrap(),
            b"print('v1')"
        );
        assert_eq!(
            snap_view.read_file("/workspace/readme.md").unwrap(),
            b"# Hello"
        );
        assert_eq!(commit_1.hash(), hash_1);

        vfs.checkout(commit_1);
        assert_eq!(vfs.read_file("/workspace/app.py").unwrap(), b"print('v1')");
        assert_eq!(vfs.read_file("/workspace/readme.md").unwrap(), b"# Hello");
        assert_eq!(vfs.root.hash(), hash_1);
    }

    #[test]
    fn invalidate_hash_on_edit() {
        let mut vfs = CowVfs::new();
        vfs.write_file("/a/b/data.txt", b"initial".to_vec())
            .unwrap();

        // Seal hash (populates OnceLock on root, a, b, and data.txt)
        let h1 = vfs.root.hash();
        assert!(vfs.root.cached_hash.get().is_some());

        // Edit file inside the same run (strong_count == 1, mutates in-place)
        vfs.write_file("/a/b/data.txt", b"modified".to_vec())
            .unwrap();

        // Cached hash on root MUST be cleared so it doesn't return stale h1
        assert!(vfs.root.cached_hash.get().is_none());
        let h2 = vfs.root.hash();
        assert_ne!(h1, h2);
    }

    #[test]
    fn merkle_determinism_and_type_separation() {
        // Insertion order MUST NOT affect root hash (BTreeMap determinism)
        let mut vfs_a = CowVfs::new();
        vfs_a.write_file("/b.txt", b"2".to_vec()).unwrap();
        vfs_a.write_file("/a.txt", b"1".to_vec()).unwrap();

        let mut vfs_b = CowVfs::new();
        vfs_b.write_file("/a.txt", b"1".to_vec()).unwrap();
        vfs_b.write_file("/b.txt", b"2".to_vec()).unwrap();

        assert_eq!(vfs_a.root.hash(), vfs_b.root.hash());

        // Empty file vs. empty directory with same name MUST have different hashes
        let mut vfs_file = CowVfs::new();
        vfs_file.write_file("/item", vec![]).unwrap();

        let mut vfs_dir = CowVfs::new();
        vfs_dir.make_dir("/item").unwrap();

        assert_ne!(vfs_file.root.hash(), vfs_dir.root.hash());
    }

    #[test]
    fn structural_sharing_untouched_subtree() {
        let mut vfs = CowVfs::new();
        vfs.write_file("/libs/heavy.py", b"import os".to_vec())
            .unwrap();
        vfs.write_file("/src/main.py", b"x = 1".to_vec()).unwrap();

        let snap = vfs.snapshot();
        let _ = snap.hash();

        // Modify only /src/main.py
        vfs.write_file("/src/main.py", b"x = 2".to_vec()).unwrap();

        // Verify /libs pointer is literally the exact same Arc allocation
        let libs_before = match snap.entries.get("libs").unwrap() {
            Node::Dir(d) => d,
            _ => panic!("Expected dir"),
        };
        let libs_after = match vfs.root.entries.get("libs").unwrap() {
            Node::Dir(d) => d,
            _ => panic!("Expected dir"),
        };

        assert!(Arc::ptr_eq(libs_before, libs_after));
        assert!(libs_after.cached_hash.get().is_some());
    }

    #[test]
    fn path_traversal_guard() {
        let mut vfs = CowVfs::new();
        assert!(
            vfs.write_file("/../../escape.txt", b"bad".to_vec())
                .is_err()
        );
        assert!(vfs.read_file("/../secret").is_err());
    }
}

#[cfg(test)]
mod chunked_file_tests {
    use super::*;

    #[test]
    fn cross_chunk_write_and_read() {
        let mut file = ChunkedFile::default();

        // Write 10 bytes right across the 64 KB boundary
        let offset = CHUNK_SIZE - 4;
        let payload = b"0123456789";
        assert_eq!(file.write_at(offset, payload), 10);
        assert_eq!(file.size, CHUNK_SIZE + 6);
        assert_eq!(file.chunks.len(), 2);

        // Read back across the boundary
        let mut buf = [0u8; 10];
        assert_eq!(file.read_at(offset, &mut buf), 10);
        assert_eq!(&buf, payload);

        // Verify skipped prefix (0..offset) was padded with zeros
        let all = file.read_all();
        assert_eq!(all.len(), CHUNK_SIZE + 6);
        assert!(all[..offset].iter().all(|&b| b == 0));
        assert_eq!(&all[offset..], payload);
    }

    #[test]
    fn sparse_skip_pads_previous_unfull_chunk() {
        let mut file = ChunkedFile::default();

        // Write 2 bytes into chunk 0 (leaves chunk 0 unfull at len = 2)
        file.write_at(0, b"HI");
        assert_eq!(file.chunks[0].len(), 2);

        // Skip past chunk 0 directly into chunk 1
        let target_offset = CHUNK_SIZE + 3;
        file.write_at(target_offset, b"OK");

        // Chunk 0 MUST now be padded to full CHUNK_SIZE so offset stay aligned
        assert_eq!(file.chunks[0].len(), CHUNK_SIZE);
        assert_eq!(file.size, target_offset + 2);

        // Verify "HI" is at 0..2, zeros fill 2..target_offset, and "OK" is at target_offset
        let mut buf = [0u8; 2];
        assert_eq!(file.read_at(0, &mut buf), 2);
        assert_eq!(&buf, b"HI");

        assert_eq!(file.read_at(target_offset, &mut buf), 2);
        assert_eq!(&buf, b"OK");
    }

    #[test]
    fn cow_chunk_sharing_across_clones() {
        let mut file_v1 = ChunkedFile::default();

        // Create a 2-chunk file (> 64 KB)
        file_v1.write_at(0, &vec![b'A'; CHUNK_SIZE + 10]);
        let hash_v1 = file_v1.hash();

        // Clone file (simulating a snapshot/commit) and edit only chunk 1
        let mut file_v2 = file_v1.clone();
        file_v2.write_at(CHUNK_SIZE + 10, b"BBBB");

        assert!(
            Arc::ptr_eq(&file_v1.chunks[0], &file_v2.chunks[0]),
            "Chunk 0 MUST still be the exact same Arc pointer (zero copy!)"
        );

        assert!(
            !Arc::ptr_eq(&file_v1.chunks[1], &file_v2.chunks[1]),
            "Chunk 1 MUST be a newly allocated Arc pointer"
        );

        // Verify v1 was untouched and hashed differ
        assert_eq!(file_v1.hash(), hash_v1);
        assert_ne!(file_v1.hash(), file_v2.hash());
    }

    #[test]
    fn read_at_eof_and_clamping() {
        let mut file = ChunkedFile::default();
        file.write_at(0, b"hello");

        // Reading past EOF returns 0 bytes
        let mut buf = [0u8; 10];
        assert_eq!(file.read_at(5, &mut buf), 0);
        assert_eq!(file.read_at(10, &mut buf), 0);

        // Reading with a buffer larger than remaining bytes clamp cleanly to EOF
        assert_eq!(file.read_at(2, &mut buf), 3);
        assert_eq!(&buf[..3], b"llo");
    }
}
