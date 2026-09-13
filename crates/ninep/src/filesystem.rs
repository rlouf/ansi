use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use rs9p::srv::{FId, Filesystem};
use rs9p::{Data, DirEntry, DirEntryData, Error, FCall, GetAttrMask, QId, QIdType, Stat, Time};

#[derive(Default)]
pub(crate) struct Handle(Mutex<usize>);

#[derive(Clone)]
pub(crate) struct ActorFilesystem(pub(crate) Arc<Mutex<Tree>>);

enum Content {
    Directory(BTreeMap<String, usize>),
    File(Vec<u8>),
}

struct Node {
    parent: usize,
    content: Content,
}

pub(crate) struct Tree(Vec<Node>);

impl Tree {
    pub(crate) fn new() -> Self {
        Self(vec![Node {
            parent: 0,
            content: Content::Directory(BTreeMap::new()),
        }])
    }

    pub(crate) fn add_actor(&mut self, actor: &str, help: &str) -> io::Result<()> {
        if actor.is_empty()
            || actor.len() > 64
            || !actor
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid actor name",
            ));
        }
        let Content::Directory(children) = &self.0[0].content else {
            unreachable!()
        };
        if children.contains_key(actor) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let actor_node = self.insert(0, actor, Content::Directory(BTreeMap::new()));
        self.insert(actor_node, "help", Content::File(help.as_bytes().to_vec()));
        self.insert(
            actor_node,
            "self",
            Content::File(format!("{actor}\n").into_bytes()),
        );
        let skills = self.insert(actor_node, "skills", Content::Directory(BTreeMap::new()));
        self.insert(
            skills,
            "help",
            Content::File(b"No skills are mounted in this initial backend.\n".to_vec()),
        );
        let tools = self.insert(actor_node, "tools", Content::Directory(BTreeMap::new()));
        self.insert(tools, "help", Content::File(b"No tool services are mounted in this initial backend. Use Bash to work with /workspace.\n".to_vec()));
        Ok(())
    }

    fn insert(&mut self, parent: usize, name: &str, content: Content) -> usize {
        let id = self.0.len();
        self.0.push(Node { parent, content });
        let Content::Directory(children) = &mut self.0[parent].content else {
            unreachable!()
        };
        children.insert(name.to_owned(), id);
        id
    }

    fn walk(&self, node: usize, name: &str) -> rs9p::Result<usize> {
        let Node { parent, content } = &self.0[node];
        let Content::Directory(children) = content else {
            return Err(Error::No(rs9p::errno::ENOTDIR));
        };
        if name == "." {
            return Ok(node);
        }
        if name == ".." {
            return Ok(*parent);
        }
        children
            .get(name)
            .copied()
            .ok_or(Error::No(rs9p::errno::ENOENT))
    }

    fn qid(&self, id: usize) -> QId {
        let typ = match &self.0[id].content {
            Content::Directory(_) => QIdType::DIR,
            Content::File(_) => QIdType::FILE,
        };
        QId {
            typ,
            version: 0,
            path: id as u64 + 1,
        }
    }

    fn stat(&self, id: usize) -> Stat {
        let (mode, nlink, size) = match &self.0[id].content {
            Content::Directory(_) => (0o040555, 2, 0),
            Content::File(bytes) => (0o100444, 1, bytes.len() as u64),
        };
        let epoch = Time { sec: 0, nsec: 0 };
        Stat {
            mode,
            uid: 0,
            gid: 0,
            nlink,
            rdev: 0,
            size,
            blksize: 4096,
            blocks: size.div_ceil(512),
            atime: epoch,
            mtime: epoch,
            ctime: epoch,
        }
    }

    fn read(&self, id: usize, offset: u64, count: u32) -> rs9p::Result<Data> {
        let Content::File(bytes) = &self.0[id].content else {
            return Err(Error::No(rs9p::errno::EISDIR));
        };
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        let end = start.saturating_add(count as usize).min(bytes.len());
        Ok(Data(bytes[start..end].to_vec()))
    }
}

impl Handle {
    fn node(&self) -> usize {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn set(&self, node: usize) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = node;
    }
}

#[async_trait]
impl Filesystem for ActorFilesystem {
    type FId = Handle;

    async fn rattach(
        &self,
        fid: &FId<Handle>,
        _afid: Option<&FId<Handle>>,
        _uname: &str,
        aname: &str,
        _n_uname: u32,
    ) -> rs9p::Result<FCall> {
        if !aname.is_empty() {
            return Err(Error::No(rs9p::errno::EACCES));
        }
        fid.aux.set(0);
        Ok(FCall::RAttach {
            qid: self.0.lock().unwrap_or_else(PoisonError::into_inner).qid(0),
        })
    }

    async fn rwalk(
        &self,
        fid: &FId<Handle>,
        newfid: &FId<Handle>,
        names: &[String],
    ) -> rs9p::Result<FCall> {
        let tree = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut node = fid.aux.node();
        let mut wqids = Vec::new();
        for name in names {
            match tree.walk(node, name) {
                Ok(next) => {
                    node = next;
                    wqids.push(tree.qid(node));
                }
                Err(error) if wqids.is_empty() => return Err(error),
                Err(_error) => break,
            }
        }
        newfid.aux.set(node);
        Ok(FCall::RWalk { wqids })
    }

    async fn rlopen(&self, fid: &FId<Handle>, flags: u32) -> rs9p::Result<FCall> {
        if flags & (3 | 0o100 | 0o1000 | 0o2000) != 0 {
            return Err(Error::No(rs9p::errno::EROFS));
        }
        let tree = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let node = fid.aux.node();
        if flags & 0o200000 != 0 && tree.qid(node).typ != QIdType::DIR {
            return Err(Error::No(rs9p::errno::ENOTDIR));
        }
        Ok(FCall::RlOpen {
            qid: tree.qid(node),
            iounit: 0,
        })
    }

    async fn rread(&self, fid: &FId<Handle>, offset: u64, count: u32) -> rs9p::Result<FCall> {
        Ok(FCall::RRead {
            data: self.0.lock().unwrap_or_else(PoisonError::into_inner).read(
                fid.aux.node(),
                offset,
                count,
            )?,
        })
    }

    async fn rgetattr(&self, fid: &FId<Handle>, requested: GetAttrMask) -> rs9p::Result<FCall> {
        let tree = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let node = fid.aux.node();
        Ok(FCall::RGetAttr {
            valid: requested & GetAttrMask::BASIC,
            qid: tree.qid(node),
            stat: tree.stat(node),
        })
    }

    async fn rreaddir(&self, fid: &FId<Handle>, offset: u64, count: u32) -> rs9p::Result<FCall> {
        let tree = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let node = fid.aux.node();
        let Content::Directory(children) = &tree.0[node].content else {
            return Err(Error::No(rs9p::errno::ENOTDIR));
        };
        let mut entries = vec![(".", node), ("..", tree.0[node].parent)];
        for (name, child) in children {
            entries.push((name.as_str(), *child));
        }
        let mut data = DirEntryData::new();
        for (position, (name, child)) in entries.into_iter().enumerate() {
            let cursor = position as u64 + 1;
            if cursor <= offset {
                continue;
            }
            let typ = match &tree.0[child].content {
                Content::Directory(_) => 4,
                Content::File(_) => 8,
            };
            let entry = DirEntry {
                qid: tree.qid(child),
                offset: cursor,
                typ,
                name: name.to_owned(),
            };
            if data.size() + entry.size() > count {
                break;
            }
            data.push(entry);
        }
        Ok(FCall::RReadDir { data })
    }

    async fn rclunk(&self, _fid: &FId<Handle>) -> rs9p::Result<FCall> {
        Ok(FCall::RClunk)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actors_have_distinct_identity_and_stable_partial_reads() {
        let mut tree = Tree::new();
        tree.add_actor("a", "first\n").unwrap();
        tree.add_actor("b", "second\n").unwrap();
        let a = tree.walk(0, "a").unwrap();
        let b = tree.walk(0, "b").unwrap();
        let help = tree.walk(a, "help").unwrap();
        assert_eq!(tree.read(help, 2, 2).unwrap().0, b"rs");
        assert_eq!(tree.read(help, 2, 2).unwrap().0, b"rs");
        assert!(tree.read(help, u64::MAX, 10).unwrap().0.is_empty());
        assert_eq!(
            tree.read(tree.walk(b, "self").unwrap(), 0, 10).unwrap().0,
            b"b\n"
        );
        assert!(tree.add_actor("a", "replacement").is_err());
        assert!(tree.add_actor("../escape", "bad").is_err());
        assert!(tree.walk(help, "..").is_err());
    }
}
