//! Saved lessons: one JSON file per lesson under `<config dir>/learn`,
//! named after the lesson's topic. A file holds the lesson as the model
//! wrote it and how far the learner got, so `--resume` asks no model.

use std::fs;
use std::io;
use std::path::PathBuf;

use gpterminal_core::fsutil::{self, Access};
use gpterminal_core::system::Timestamp;
use gpterminal_core::{Failure, Paths};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::lesson::Lesson;

#[cfg(test)]
mod tests;

pub const SCHEMA_VERSION: u32 = 1;
const MAX_NAME_CHARS: usize = 48;
/// How many hexadecimal digits of a topic's hash go into a name.
const HASH_CHARS: usize = 8;
/// How many of the lines typed at a lesson's prompt it keeps.
pub const MAX_HISTORY: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Passed,
    Skipped,
    /// The learner asked for the solution.
    Revealed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub status: Status,
    /// How many of the learner's lines were checked against the exercise.
    pub attempts: u32,
}

impl Progress {
    /// Records how the step ended. A solved exercise stays solved and a
    /// solution that was shown stays shown, whatever happens on a later
    /// visit; a step that was skipped can still be solved.
    pub fn settle(&mut self, status: Status) {
        if matches!(self.status, Status::Pending | Status::Skipped) {
            self.status = status;
        }
    }
}

/// What the learner did with the exercises of a lesson.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tally {
    pub exercises: usize,
    pub solved: usize,
    pub skipped: usize,
    pub revealed: usize,
}

/// A saved lesson.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub schema_version: u32,
    pub topic: String,
    pub level: String,
    pub created_at: Timestamp,
    pub opened_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<Timestamp>,
    /// The facts about the machine the lesson was written for.
    pub system: String,
    pub lesson: Lesson,
    /// One entry per step of the lesson.
    pub steps: Vec<Progress>,
    /// The index of the step to show next; the number of steps once the
    /// lesson is over.
    pub current_step: usize,
    /// What the learner typed at the lesson's prompt, oldest first: the
    /// prompt's history when the lesson is taken up again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<String>,
}

impl Record {
    pub fn new(topic: &str, level: &str, system: String, lesson: Lesson, now: Timestamp) -> Record {
        Record {
            schema_version: SCHEMA_VERSION,
            topic: topic.to_owned(),
            level: level.to_owned(),
            created_at: now,
            opened_at: now,
            finished_at: None,
            system,
            steps: vec![
                Progress {
                    status: Status::Pending,
                    attempts: 0,
                };
                lesson.steps.len()
            ],
            lesson,
            current_step: 0,
            history: Vec::new(),
        }
    }

    /// Adds a line typed at the prompt to the lesson's history, unless it
    /// repeats the last one.
    pub fn remember(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() || self.history.last().is_some_and(|last| last == line) {
            return;
        }
        self.history.push(line.to_owned());
        let surplus = self.history.len().saturating_sub(MAX_HISTORY);
        self.history.drain(..surplus);
    }

    pub fn is_finished(&self) -> bool {
        self.finished_at.is_some()
    }

    /// Whether anything would be lost by replacing the lesson.
    pub fn has_progress(&self) -> bool {
        self.current_step > 0
            || self
                .steps
                .iter()
                .any(|step| step.status != Status::Pending || step.attempts > 0)
    }

    pub fn tally(&self) -> Tally {
        let of_exercises = |status: Status| {
            self.lesson
                .steps
                .iter()
                .zip(&self.steps)
                .filter(|(step, progress)| step.exercise.is_some() && progress.status == status)
                .count()
        };
        Tally {
            exercises: self
                .lesson
                .steps
                .iter()
                .filter(|step| step.exercise.is_some())
                .count(),
            solved: of_exercises(Status::Passed),
            skipped: of_exercises(Status::Skipped),
            revealed: of_exercises(Status::Revealed),
        }
    }

    /// `step 3 of 6`, or `complete`.
    pub fn progress(&self) -> String {
        if self.is_finished() {
            "complete".to_owned()
        } else {
            format!(
                "step {} of {}",
                (self.current_step + 1).min(self.steps.len()),
                self.steps.len()
            )
        }
    }
}

/// The saved lessons, most recently opened first, and the files that are
/// not lessons this version can read.
#[derive(Debug, Default)]
pub struct Saved {
    pub lessons: Vec<(String, Record)>,
    pub unreadable: Vec<(PathBuf, String)>,
}

#[derive(Debug, Clone)]
pub struct LessonStore {
    dir: PathBuf,
}

impl LessonStore {
    pub fn new(paths: &Paths) -> LessonStore {
        LessonStore {
            dir: paths.learn_dir(),
        }
    }

    fn file_of(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.json"))
    }

    /// Writes the lesson under `name`, replacing the one saved there.
    pub fn save(&self, name: &str, record: &Record) -> Result<(), Failure> {
        let file = self.file_of(name);
        let cannot_save = |source: io::Error| {
            Failure::new(format!("cannot save the lesson to {}", file.display()))
                .with_source(source)
        };
        let mut text = serde_json::to_string_pretty(record)
            .map_err(|error| cannot_save(io::Error::other(error)))?;
        text.push('\n');
        fsutil::write_atomic(&file, text.as_bytes(), Access::Private).map_err(cannot_save)
    }

    /// The lesson saved under `name`; `None` when there is none.
    pub fn load(&self, name: &str) -> Result<Option<Record>, Failure> {
        if !is_name(name) {
            return Ok(None);
        }
        let file = self.file_of(name);
        let text = match fs::read_to_string(&file) {
            Ok(text) => text,
            // No lesson is there, nor a directory to hold one.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            Err(error) => {
                return Err(
                    Failure::new(format!("cannot read the lesson in {}", file.display()))
                        .with_source(error),
                );
            }
        };
        read(&text).map(Some).map_err(|problem| {
            Failure::new(format!(
                "{} is not a lesson this version can use: {problem}",
                file.display()
            ))
            .with_hint("move or remove the file, and the lesson can be started again")
        })
    }

    pub fn list(&self) -> Result<Saved, Failure> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Saved::default()),
            Err(error) => {
                return Err(Failure::new(format!(
                    "cannot list the lessons in {}",
                    self.dir.display()
                ))
                .with_source(error));
            }
        };
        let mut saved = Saved::default();
        for entry in entries.flatten() {
            let file = entry.path();
            let name = match (file.file_stem(), file.extension()) {
                (Some(stem), Some(extension)) if extension == "json" => stem.to_string_lossy(),
                _ => continue,
            };
            if !is_name(&name) {
                continue;
            }
            match fs::read_to_string(&file)
                .map_err(|error| error.to_string())
                .and_then(|text| read(&text))
            {
                Ok(record) => saved.lessons.push((name.into_owned(), record)),
                Err(problem) => saved.unreadable.push((file, problem)),
            }
        }
        saved
            .lessons
            .sort_by(|(a_name, a), (b_name, b)| (b.opened_at, a_name).cmp(&(a.opened_at, b_name)));
        Ok(saved)
    }
}

fn read(text: &str) -> Result<Record, String> {
    let record: Record = serde_json::from_str(text).map_err(|error| error.to_string())?;
    if record.schema_version > SCHEMA_VERSION {
        return Err(format!(
            "it was written by a newer GPTerminal (format {})",
            record.schema_version
        ));
    }
    if record.steps.len() != record.lesson.steps.len() || record.current_step > record.steps.len() {
        return Err("its progress does not match its steps".to_owned());
    }
    Ok(record)
}

/// The name a lesson on `topic` is saved under: its letters and digits in
/// lower case, everything else a dash. A topic without any (one written in
/// another script) gets a name made from its hash, so that two such topics
/// do not share a file.
pub fn slug(topic: &str) -> String {
    let mut slug = String::new();
    for c in topic.trim().chars() {
        if slug.len() == MAX_NAME_CHARS {
            break;
        }
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        format!("lesson-{}", hash(topic))
    } else {
        slug.to_owned()
    }
}

/// The names a lesson on `topic` may be saved under, the first preferred:
/// its [`slug`], and the slug with the topic's hash for when the first is
/// taken. Topics the slug cannot tell apart (`C`, `C++` and `C#`, or two
/// long ones that begin alike) differ in the second.
pub fn names(topic: &str) -> [String; 2] {
    let slug = slug(topic);
    // A slug is ASCII, so any length is a character boundary.
    let stem = slug[..slug.len().min(MAX_NAME_CHARS - HASH_CHARS - 1)].trim_end_matches('-');
    let hashed = format!("{stem}-{}", hash(topic));
    [slug, hashed]
}

/// Whether a lesson saved for the topic `saved` is one on `topic`: the same
/// words, whatever their case and the space between them.
pub fn same_topic(saved: &str, topic: &str) -> bool {
    normal(saved) == normal(topic)
}

fn normal(topic: &str) -> String {
    topic
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn hash(topic: &str) -> String {
    Sha256::digest(normal(topic).as_bytes())
        .iter()
        .take(HASH_CHARS / 2)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Whether `name` is one [`slug`] makes. Anything else is no lesson's name,
/// and in particular nothing that leads out of the lessons' directory.
pub fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_CHARS
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}
