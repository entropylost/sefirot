//! A linear list of GPU commands, grouped into named sections.
//!
//! Commands run in the order they are pushed. The section a command belongs to is decided by the
//! [`CommandTreeView`] it is pushed through, so every command is attributed to a section whether or
//! not it has a name. Once executed, a tree can be given to a [`Profiler`](profile::Profiler).

use std::ops::AddAssign;
use std::panic::Location;
use std::sync::SyncView;
use std::time::{Duration, Instant};

use static_assertions::assert_impl_all;

use crate::prelude::*;
use crate::utils::FnRelease;

pub mod copy;
pub use copy::CopyExt;
pub mod profile;
mod record;
#[cfg(feature = "trace")]
mod timing;

use record::{NodeId, Origin, Record};

/// Something which is dropped once the commands it was pushed with have finished.
pub type Release = SyncView<Box<dyn Send>>;

/// Commands which have not been pushed to a [`CommandTree`] yet.
#[must_use = "nodes do nothing until they are executed or pushed to a `CommandTree`"]
pub enum Node {
    Section {
        /// Unnamed sections are merged into the section they are pushed to.
        name: Option<String>,
        children: Vec<Node>,
        release: Vec<Release>,
        /// See [`AsNode::exclude`]. This applies to everything in the section.
        exclude: bool,
    },
    Command {
        name: Option<String>,
        command: Command<'static, 'static>,
        release: Vec<Release>,
        /// See [`AsNode::exclude`].
        exclude: bool,
    },
}

pub trait AsNode: Sized {
    fn into_node(self) -> Node;

    /// Names a command, or turns a tuple or `Vec` into a named section.
    /// Replaces the existing name if there is one.
    fn name(self, name: impl AsRef<str>) -> Node {
        let mut node = self.into_node();
        let (Node::Section { name: slot, .. } | Node::Command { name: slot, .. }) = &mut node;
        *slot = Some(name.as_ref().to_string());
        node
    }
    /// Leaves the commands out of profiles. They still run in the same place, but they are not
    /// listed and their time is not part of any section or of the frame.
    fn exclude(self) -> Node {
        let mut node = self.into_node();
        let (Node::Section { exclude, .. } | Node::Command { exclude, .. }) = &mut node;
        *exclude = true;
        node
    }
    /// Keeps `release` alive until the commands have finished.
    fn release(self, release: impl Send + 'static) -> Node {
        let mut node = self.into_node();
        let (Node::Section { release: list, .. } | Node::Command { release: list, .. }) = &mut node;
        list.push(SyncView::new(Box::new(release)));
        node
    }
    /// Calls `release` once the commands have finished.
    fn release_fn(self, release: impl FnOnce() + Send + 'static) -> Node {
        self.release(FnRelease::new(release))
    }
    #[track_caller]
    fn execute(self) {
        let mut tree = CommandTree::new();
        tree += self;
        tree.execute();
    }
    #[track_caller]
    fn execute_blocking(self) {
        let mut tree = CommandTree::new();
        tree += self;
        tree.execute_blocking();
    }
}
impl AsNode for Node {
    fn into_node(self) -> Node {
        self
    }
}
impl AsNode for Command<'static, 'static> {
    fn into_node(self) -> Node {
        Node::Command {
            name: None,
            command: self,
            release: Vec::new(),
            exclude: false,
        }
    }
}
impl<X: AsNode> AsNode for Option<X> {
    fn into_node(self) -> Node {
        unnamed_section(self.into_iter().map(X::into_node).collect())
    }
}
impl<X: AsNode> AsNode for Vec<X> {
    fn into_node(self) -> Node {
        unnamed_section(self.into_iter().map(X::into_node).collect())
    }
}

fn unnamed_section(children: Vec<Node>) -> Node {
    Node::Section {
        name: None,
        children,
        release: Vec::new(),
        exclude: false,
    }
}

macro_rules! impl_tuple_node {
    () => {};
    ($S1:ident $(, $Sn:ident)*) => {
        #[allow(non_snake_case)]
        impl<$S1: AsNode $(, $Sn: AsNode)*> AsNode for ($S1, $($Sn,)*) {
            fn into_node(self) -> Node {
                let ($S1, $($Sn,)*) = self;
                unnamed_section(vec![$S1.into_node() $(, $Sn.into_node())*])
            }
        }
        impl_tuple_node!($($Sn),*);
    };
}
impl_tuple_node!(S0, S1, S2, S3, S4, S5, S6, S7, S8, S9, S10, S11, S12, S13, S14, S15);

/// Commands grouped by frame and section, in the order they run.
///
/// Pushing to the tree directly adds to the root section of the current frame.
pub struct CommandTree {
    record: Record,
    /// The id is `None` for commands which are excluded from profiles.
    pending: Vec<(Option<NodeId>, SyncView<Command<'static, 'static>>)>,
    releases: Vec<Release>,
    timed: bool,
    started: Instant,
    last_execute: Option<Instant>,
}
assert_impl_all!(CommandTree: Send, Sync);

impl Default for CommandTree {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandTree {
    pub fn new() -> Self {
        Self {
            record: Record::new(),
            pending: Vec::new(),
            releases: Vec::new(),
            timed: false,
            started: Instant::now(),
            last_execute: None,
        }
    }
    /// Whether to time each command. This makes every execute blocking.
    ///
    /// Does nothing unless the `trace` feature is enabled.
    pub fn timed(mut self, timed: bool) -> Self {
        self.timed = timed && cfg!(feature = "trace");
        self
    }

    /// The root section of the current frame.
    pub fn root(&mut self) -> CommandTreeView<'_> {
        let section = self.record.root();
        CommandTreeView {
            tree: self,
            section,
        }
    }
    /// Starts a new frame. This does not execute anything.
    pub fn finish_frame(&mut self) {
        self.record.finish_frame();
    }
    /// Whether nothing has been pushed to the current frame.
    pub fn is_frame_empty(&self) -> bool {
        self.record.is_frame_empty()
    }

    /// See [`CommandTreeView::section`].
    pub fn section(&mut self, name: impl AsRef<str>) -> CommandTreeView<'_> {
        let section = self.record.add_section(self.record.root(), name.as_ref());
        CommandTreeView {
            tree: self,
            section,
        }
    }
    /// See [`CommandTreeView::execute`].
    pub fn execute(&mut self) {
        self.submit(false);
    }
    /// See [`CommandTreeView::execute_blocking`].
    pub fn execute_blocking(&mut self) {
        self.submit(true);
    }

    fn insert(
        &mut self,
        parent: NodeId,
        node: Node,
        location: &'static Location<'static>,
        index: &mut u32,
        excluded: bool,
    ) {
        match node {
            Node::Section {
                name,
                children,
                release,
                exclude,
            } => {
                let excluded = excluded || exclude;
                let id = match name {
                    Some(name) if !excluded => self.record.add_section(parent, &name),
                    _ => parent,
                };
                for child in children {
                    self.insert(id, child, location, index, excluded);
                }
                self.releases.extend(release);
            }
            Node::Command {
                name,
                command,
                release,
                exclude,
            } => {
                // The index still counts excluded commands, so that excluding one does not rename
                // the others.
                let index = std::mem::replace(index, *index + 1);
                if excluded || exclude {
                    self.pending.push((None, SyncView::new(command)));
                    self.releases.extend(release);
                    return;
                }
                let origin = Origin {
                    location,
                    index,
                    description: if self.timed {
                        describe(&command)
                    } else {
                        String::new()
                    },
                };
                let id = self.record.add_command(parent, name, origin);
                self.pending.push((Some(id), SyncView::new(command)));
                self.releases.extend(release);
            }
        }
    }

    fn submit(&mut self, blocking: bool) {
        let pending = std::mem::take(&mut self.pending);
        let releases = std::mem::take(&mut self.releases);

        #[cfg(feature = "trace")]
        if self.timed {
            let (ids, commands): (Vec<_>, Vec<_>) = pending
                .into_iter()
                .map(|(id, command)| (id, command.into_inner()))
                .unzip();
            let times = timing::execute_timed(commands);
            drop(releases);
            for (id, time) in ids.into_iter().zip(times) {
                if let Some(id) = id {
                    self.record.set_time(id, time);
                }
            }
            self.last_execute = Some(Instant::now());
            return;
        }

        let scope = DEVICE.default_stream().scope();
        // The releases can hold locks which the caller is about to take, so they must not stay in
        // the tree.
        scope.submit_with_callback(
            pending.into_iter().map(|(_, command)| command.into_inner()),
            move || drop(releases),
        );
        if blocking {
            drop(scope);
        } else {
            scope.detach();
        }
        self.last_execute = Some(Instant::now());
    }

    /// Time from creating the tree to the end of the last execute.
    fn host_time(&self) -> Duration {
        self.last_execute
            .map_or(Duration::ZERO, |end| end - self.started)
    }
}
impl<T: AsNode> AddAssign<T> for CommandTree {
    #[track_caller]
    fn add_assign(&mut self, rhs: T) {
        let root = self.record.root();
        self.insert(root, rhs.into_node(), Location::caller(), &mut 0, false);
    }
}
impl Drop for CommandTree {
    fn drop(&mut self) {
        if !self.pending.is_empty() && !std::thread::panicking() {
            eprintln!(
                "warning: dropped a `CommandTree` with {} commands that were never executed",
                self.pending.len()
            );
        }
    }
}

fn describe(command: &Command<'static, 'static>) -> String {
    format!("{command:?}")
}

/// A section of a [`CommandTree`]. Everything pushed to it belongs to that section.
#[must_use = "commands must be pushed to the returned view to be part of the section"]
pub struct CommandTreeView<'t> {
    tree: &'t mut CommandTree,
    section: NodeId,
}
impl CommandTreeView<'_> {
    /// Opens a section within this one.
    pub fn section(&mut self, name: impl AsRef<str>) -> CommandTreeView<'_> {
        let section = self.tree.record.add_section(self.section, name.as_ref());
        CommandTreeView {
            tree: self.tree,
            section,
        }
    }
    /// Runs all pending commands in the tree, including those outside of this section.
    pub fn execute(&mut self) {
        self.tree.submit(false);
    }
    /// Runs all pending commands in the tree, including those outside of this section, and waits
    /// for them to finish.
    pub fn execute_blocking(&mut self) {
        self.tree.submit(true);
    }
}
impl<T: AsNode> AddAssign<T> for CommandTreeView<'_> {
    #[track_caller]
    fn add_assign(&mut self, rhs: T) {
        self.tree.insert(
            self.section,
            rhs.into_node(),
            Location::caller(),
            &mut 0,
            false,
        );
    }
}
