use std::panic::Location;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct NodeId(pub(super) usize);

/// Where a command was pushed, and what it does.
#[derive(Debug, Clone)]
pub(super) struct Origin {
    pub location: &'static Location<'static>,
    /// Index among the commands pushed at once.
    pub index: u32,
    pub description: String,
}

#[derive(Debug)]
pub(super) struct NodeRecord {
    /// `None` for the root of a frame.
    pub parent: Option<NodeId>,
    pub name: Option<String>,
    /// `None` for sections.
    pub origin: Option<Origin>,
    /// In milliseconds. Set by a timed execute.
    pub time: Option<f32>,
}

/// The structure and timings of a [`CommandTree`](super::CommandTree), without the commands.
///
/// Nodes always come after their parent, and the nodes of a frame are contiguous.
#[derive(Debug)]
pub(super) struct Record {
    nodes: Vec<NodeRecord>,
    frames: Vec<NodeId>,
}
impl Record {
    pub fn new() -> Self {
        let mut this = Self {
            nodes: Vec::new(),
            frames: Vec::new(),
        };
        this.finish_frame();
        this
    }
    fn add(&mut self, node: NodeRecord) -> NodeId {
        self.nodes.push(node);
        NodeId(self.nodes.len() - 1)
    }
    pub fn root(&self) -> NodeId {
        *self.frames.last().unwrap()
    }
    pub fn finish_frame(&mut self) {
        let root = self.add(NodeRecord {
            parent: None,
            name: None,
            origin: None,
            time: None,
        });
        self.frames.push(root);
    }
    pub fn is_frame_empty(&self) -> bool {
        self.root().0 + 1 == self.nodes.len()
    }
    pub fn add_section(&mut self, parent: NodeId, name: &str) -> NodeId {
        self.add(NodeRecord {
            parent: Some(parent),
            name: Some(name.to_string()),
            origin: None,
            time: None,
        })
    }
    pub fn add_command(&mut self, parent: NodeId, name: Option<String>, origin: Origin) -> NodeId {
        self.add(NodeRecord {
            parent: Some(parent),
            name,
            origin: Some(origin),
            time: None,
        })
    }
    #[cfg(any(feature = "trace", test))]
    pub fn set_time(&mut self, id: NodeId, time: f32) {
        self.nodes[id.0].time = Some(time);
    }
    /// The nodes of each frame, starting with its root. Leaves out the current frame if it is
    /// empty.
    pub fn frames(&self) -> impl Iterator<Item = (NodeId, &[NodeRecord])> {
        let count = self.frames.len() - self.is_frame_empty() as usize;
        (0..count).map(|i| {
            let start = self.frames[i];
            let end = self.frames.get(i + 1).map_or(self.nodes.len(), |x| x.0);
            (start, &self.nodes[start.0..end])
        })
    }
}
