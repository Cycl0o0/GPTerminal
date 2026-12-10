//! How the engine starts programs and tasks, with the two things the shell
//! must know about them: which processes it has started, and whether every
//! task it spawned has begun to run.

use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use brush_core::extensions::{
    DefaultProcessLauncher, DefaultTaskSpawner, ProcessLauncher, TaskSpawner,
};
use brush_core::processes::{ChildProcess, LaunchRequest};
use brush_core::tasks::TaskHandle;

/// The processes the shell has started, by process id. Clones share one
/// list.
#[derive(Clone, Default)]
pub(crate) struct Children(Arc<Mutex<Vec<i32>>>);

impl Children {
    /// The ones that have not been seen to end.
    pub(crate) fn running(&self) -> Vec<i32> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Starts programs the way the engine does and remembers their process ids.
///
/// The engine keeps a process group only for jobs that were stopped. A
/// program started with `&`, or running in the foreground, is in no table of
/// its own, and a shell whose terminal hangs up must still reach it.
#[derive(Clone, Default)]
pub(super) struct Launcher {
    pub(super) children: Children,
}

impl ProcessLauncher for Launcher {
    fn spawn(&self, request: LaunchRequest) -> Result<ChildProcess, std::io::Error> {
        let child = DefaultProcessLauncher.spawn(request)?;
        #[cfg(unix)]
        if let Some(pid) = child.pid() {
            let mut children = self
                .children
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // The engine reaps its children itself; the list is cleared of
            // the ones that are gone whenever it grows.
            children.retain(|pid| exists(*pid));
            children.push(pid);
        }
        Ok(child)
    }

    fn exec(&self, request: LaunchRequest) -> std::io::Error {
        DefaultProcessLauncher.exec(request)
    }
}

#[cfg(unix)]
fn exists(pid: i32) -> bool {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
}

/// Spawns the engine's tasks (`&` jobs, pipeline stages, substitutions) and
/// counts the ones that have not been polled yet.
///
/// A job that is one program starts it in its first poll. A shell that exits
/// right after `cmd &` must let that poll happen, or the program is never
/// started.
#[derive(Clone, Default)]
pub(super) struct Tasks {
    unstarted: Arc<AtomicUsize>,
}

impl Tasks {
    pub(super) fn all_started(&self) -> bool {
        self.unstarted.load(Ordering::SeqCst) == 0
    }

    fn track<F: Future>(&self, future: F) -> Tracked<F> {
        self.unstarted.fetch_add(1, Ordering::SeqCst);
        Tracked {
            future: Box::pin(future),
            unstarted: Some(self.unstarted.clone()),
        }
    }
}

impl TaskSpawner for Tasks {
    fn spawn<F>(&self, future: F) -> TaskHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        DefaultTaskSpawner.spawn(self.track(future))
    }

    fn spawn_blocking<F>(
        &self,
        future: F,
    ) -> impl Future<Output = TaskHandle<F::Output>> + Send + use<F>
    where
        F: Future + Send + 'static,
        F::Output: Send + Sync + 'static,
    {
        DefaultTaskSpawner.spawn_blocking(self.track(future))
    }
}

struct Tracked<F> {
    future: Pin<Box<F>>,
    /// The counter this task is still part of: until its first poll returns.
    unstarted: Option<Arc<AtomicUsize>>,
}

impl<F> Tracked<F> {
    fn started(&mut self) {
        if let Some(unstarted) = self.unstarted.take() {
            unstarted.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl<F: Future> Future for Tracked<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<F::Output> {
        let output = self.future.as_mut().poll(context);
        self.started();
        output
    }
}

impl<F> Drop for Tracked<F> {
    fn drop(&mut self) {
        // A task the runtime never polled is not waited for.
        self.started();
    }
}
