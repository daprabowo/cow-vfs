use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

pub type Hash = [u8; 32];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    File(Arc<File>),
    Dir(Arc<Dir>),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct File {
    pub data: Vec<u8>,
    pub cached_hash: OnceLock<Hash>,
}

impl File {
    pub fn hash(&self) -> Hash {
        *self.cached_hash.get_or_init(|| {
            let mut hasher = blake3::Hasher::new();
            hasher.update(b"FILE_NODE");
            hasher.update(&self.data);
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
                Node::Dir(d) => node = Arc::make_mut(d),
                Node::File(_) => return Err("Path segment is a file"),
            }
        }

        Ok(())
    }

    pub fn read_file(&self, path: &str) -> Result<&[u8], &'static str> {
        let parts = parse_path(path)?;
        let (file_name, dir_parts) = parts.split_last().ok_or("Cannot read root as file")?;

        let mut node = &self.root;
        for part in dir_parts {
            match node.entries.get(*part) {
                Some(Node::Dir(d)) => node = d,
                Some(Node::File(_)) => return Err("Not a directory"),
                None => return Err("Directory not found"),
            }
        }

        match node.entries.get(*file_name) {
            Some(Node::File(f)) => Ok(&f.data),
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
                Node::Dir(d) => {
                    node = Arc::make_mut(d);
                    node.cached_hash = OnceLock::new();
                }
                Node::File(_) => return Err("Parent is a file"),
            }
        }

        node.entries.insert(
            file_name.to_string(),
            Node::File(Arc::new(File {
                data,
                cached_hash: OnceLock::new(),
            })),
        );

        Ok(())
    }

    pub fn remove(&mut self, path: &str) -> Result<(), &'static str> {
        let parts = parse_path(path)?;
        let (target_name, dir_parts) = parts.split_last().ok_or("Cannot remove root node")?;

        let mut node = Arc::make_mut(&mut self.root);
        for part in dir_parts {
            match node.entries.get_mut(*part) {
                Some(Node::Dir(d)) => node = Arc::make_mut(d),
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
