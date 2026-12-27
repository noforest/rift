use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use objc2_core_foundation::CGRect;
use serde::{Deserialize, Serialize};
use serde_with::serde_as;
use tracing::warn;

use crate::common::collections::HashMap;
use crate::layout_engine::LayoutEngine;
use crate::sys::geometry::CGRectDef;

/// A drag changes the frame many times a second; only its outcome is worth a write.
const COALESCE: Duration = Duration::from_millis(500);

/// The last frame given to a floating window of each app, by bundle id.
#[derive(Debug, Default)]
pub struct AppFrames {
    frames: HashMap<String, CGRect>,
    /// Only a store loaded from disk writes back to it.
    writer: Option<Sender<(String, CGRect)>>,
}

#[serde_as]
#[derive(Clone, Default, Serialize, Deserialize)]
struct Stored(#[serde_as(as = "HashMap<_, CGRectDef>")] HashMap<String, CGRect>);

impl AppFrames {
    /// Reads `path` and keeps it up to date from then on.
    pub fn load(path: PathBuf) -> Self {
        let stored = read(&path);
        let frames = stored.0.clone();
        let (writer, changes) = crossbeam_channel::unbounded();
        let spawned = std::thread::Builder::new()
            .name("floating-frames".into())
            .spawn(move || write_changes(&path, stored, &changes));
        if let Err(error) = &spawned {
            warn!(%error, "Floating frames will not be saved");
        }
        Self {
            frames,
            writer: spawned.is_ok().then_some(writer),
        }
    }

    pub(crate) fn get(&self, bundle_id: &str) -> Option<CGRect> {
        self.frames.get(bundle_id).copied()
    }

    pub(crate) fn record(&mut self, bundle_id: &str, frame: CGRect) {
        if self.frames.insert(bundle_id.to_owned(), frame) != Some(frame)
            && let Some(writer) = &self.writer
        {
            let _ = writer.send((bundle_id.to_owned(), frame));
        }
    }
}

fn read(path: &Path) -> Stored {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            if error.kind() != ErrorKind::NotFound {
                warn!(path = %path.display(), %error, "Could not read the floating frames");
            }
            return Stored::default();
        }
    };
    let valid = |frame: &CGRect| {
        let CGRect { origin, size } = frame;
        [origin.x, origin.y, size.width, size.height].iter().all(|v| v.is_finite())
            && size.width > 0.0
            && size.height > 0.0
    };
    match ron::from_str::<Stored>(&text) {
        Ok(stored) if stored.0.values().all(valid) => return stored,
        Ok(_) => warn!(path = %path.display(), "Ignoring floating frames with an invalid size"),
        Err(error) => warn!(path = %path.display(), %error, "Ignoring invalid floating frames"),
    }
    Stored::default()
}

/// Runs until the store is dropped, then writes what is left.
fn write_changes(path: &Path, mut stored: Stored, changes: &Receiver<(String, CGRect)>) {
    while let Ok(change) = changes.recv() {
        stored.0.extend([change]);
        let deadline = Instant::now() + COALESCE;
        while let Ok(change) = changes.recv_deadline(deadline) {
            stored.0.extend([change]);
        }
        let saved = ron::to_string(&stored)
            .map_err(std::io::Error::other)
            .and_then(|text| LayoutEngine::write_atomically(path, &text));
        if let Err(error) = saved {
            warn!(path = %path.display(), %error, "Could not save the floating frames");
        }
    }
}

#[cfg(test)]
mod tests {
    use objc2_core_foundation::{CGPoint, CGSize};

    use super::*;

    #[test]
    fn frames_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("floating.ron");
        let frame = |x| CGRect::new(CGPoint::new(x, -20.5), CGSize::new(300.0, 200.0));
        let (writer, changes) = crossbeam_channel::unbounded();
        let mut frames = AppFrames {
            writer: Some(writer),
            ..Default::default()
        };
        frames.record("com.a", frame(1.0));
        frames.record("com.b", frame(2.0));
        frames.record("com.a", frame(3.0));
        drop(frames);
        write_changes(&path, read(&path), &changes);

        let loaded = AppFrames::load(path);
        assert_eq!(loaded.get("com.a"), Some(frame(3.0)));
        assert_eq!(loaded.get("com.b"), Some(frame(2.0)));
    }

    #[test]
    fn an_invalid_file_starts_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("floating.ron");
        let entry = |x, w| {
            format!(r#"({{"com.a":(origin:(x:{x},y:0.0),size:(width:{w},height:9.0))}})"#)
        };
        std::fs::write(&path, entry("1.0", "9.0")).unwrap();
        assert_eq!(read(&path).0.len(), 1);
        for text in [
            "not ron".into(),
            entry("NaN", "9.0"),
            entry("1.0", "inf"),
            entry("1.0", "0.0"),
            entry("1.0", "-9.0"),
        ] {
            std::fs::write(&path, &text).unwrap();
            assert!(read(&path).0.is_empty(), "{text}");
        }
    }
}
