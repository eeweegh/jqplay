use crate::ansi::Document;
use crate::app::{ResultCount, count_results};
use crate::jq::{self, Handle, Options, Output};
use std::sync::Arc;

// What to ask jq; at most one job per kind is in flight at a time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobKind {
    Validate,
    Pretty { slurp: bool },
    Run { filter: String, options: Options },
    Paths { slurp: bool },
}

impl JobKind {
    pub const SLOTS: usize = 4;

    pub fn slot(&self) -> usize {
        match self {
            Self::Validate => 0,
            Self::Pretty { .. } => 1,
            Self::Run { .. } => 2,
            Self::Paths { .. } => 3,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Job {
    pub generation: u64,
    pub json: Arc<str>,
    pub kind: JobKind,
    pub handle: Handle,
    // The colour setting when the job was asked for; the result is laid out for it.
    pub color: bool,
}

// A jq run whose output is shown in a pane, with everything the pane needs already worked out, so the event
// loop only has to pick it up: the laid-out text (for the colour setting the job was asked with) and, for a
// filter, the item count.
#[derive(Debug)]
pub struct Shown {
    pub output: Output,
    // Present when the run succeeded.
    pub doc: Option<Arc<Document>>,
    pub color: bool,
    pub count: Option<ResultCount>,
}

impl Shown {
    fn new(output: Output, color: bool, count: Option<ResultCount>) -> Self {
        let doc = output.ok().then(|| Arc::new(Document::new(&output.stdout, color)));
        Self { output, doc, color, count }
    }

    // The document for the colour setting `color`: the prepared one, unless the setting changed since.
    pub fn document(&self, color: bool) -> Arc<Document> {
        match &self.doc {
            Some(doc) if self.color == color => Arc::clone(doc),
            _ => Arc::new(Document::new(&self.output.stdout, color)),
        }
    }
}

#[derive(Debug)]
pub enum JobResult {
    Output(Output),
    Shown(Shown),
    Paths(Result<Vec<String>, Output>),
}

#[derive(Debug)]
pub struct Reply {
    pub generation: u64,
    pub kind: JobKind,
    pub result: JobResult,
}

impl JobResult {
    // A superseded or abandoned run says nothing about the current state and must not be cached.
    pub fn cancelled(&self) -> bool {
        match self {
            Self::Output(out) => out.cancelled(),
            Self::Shown(shown) => shown.output.cancelled(),
            Self::Paths(res) => res.as_ref().is_err_and(Output::cancelled),
        }
    }
}

pub fn execute(job: Job) -> Reply {
    let handle = &job.handle;
    let result = match &job.kind {
        JobKind::Validate => JobResult::Output(jq::validate(&job.json, handle)),
        JobKind::Pretty { slurp } => {
            JobResult::Shown(Shown::new(jq::pretty(&job.json, *slurp, handle), job.color, None))
        }
        JobKind::Run { filter, options } => {
            let output = jq::run_filter(&job.json, filter, *options, handle);
            let count = if output.ok() { count_results(&output.stdout, options.raw) } else { None };
            JobResult::Shown(Shown::new(output, job.color, count))
        }
        JobKind::Paths { slurp } => JobResult::Paths(jq::paths(&job.json, *slurp, handle)),
    };
    Reply { generation: job.generation, kind: job.kind, result }
}
