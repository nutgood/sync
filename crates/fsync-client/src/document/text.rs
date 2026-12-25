//! Bridge a plain text editor to a collaborative document. Only changed
//! characters are replaced. The map, ordered list, tags and unrelated rich
//! text marks aren't part of a text file and are never written by this path.
use super::{Content, Document, Edit, Frontier, Style};
use crate::Error;
use similar::{Algorithm, DiffTag, capture_diff_slices_deadline};

impl Document {
    /// Merge a text editor's save against the exact revision it opened.
    /// Positions are Unicode scalars. Missing history fails the save so the
    /// caller can keep a separate copy instead of overwriting newer changes.
    pub async fn edit_text_at(&self, base: &Frontier, text: &str) -> Result<Frontier, Error> {
        if text.len() > fsync_document::MAX_VISIBLE {
            return Err(Error::InvalidArgument(
                "This text exceeds the document size limit.".into(),
            ));
        }
        let original = self.read_at(base).await?;
        let edits = changes(&original, text);
        if edits.is_empty() {
            return Ok(base.clone());
        }
        self.edit_at(base, &edits).await
    }
}

fn changes(base: &Content, text: &str) -> Vec<Edit> {
    let mut before = Vec::new();
    let mut marks = Vec::new();
    for run in &base.runs {
        let styles = run
            .styles
            .iter()
            .fold(0u8, |mask, s| mask | (1 << *s as u8));
        before.extend(run.text.chars());
        marks.resize(before.len(), styles);
    }
    let after: Vec<_> = text.chars().collect();
    let mut edits = Vec::new();
    // A paste replacing a whole 512 KiB document can otherwise spend
    // minutes searching for the shortest possible edit script. Keep the
    // equal regions already found and replace the remaining changed text.
    #[cfg(not(target_arch = "wasm32"))]
    let deadline = std::time::Instant::now().checked_add(std::time::Duration::from_millis(150));
    #[cfg(target_arch = "wasm32")]
    let deadline = None;
    for op in capture_diff_slices_deadline(Algorithm::Myers, &before, &after, deadline) {
        if op.tag() == DiffTag::Equal {
            continue;
        }
        let old = op.old_range();
        let new = op.new_range();
        edits.push(Edit::Splice {
            at: new.start,
            delete: old.len(),
            insert: after[new.clone()].iter().collect(),
        });
        // Loro handles ordinary insertion boundaries. When the entire
        // marked span was replaced, also carry its common attributes over.
        if !old.is_empty() && !new.is_empty() {
            let common = marks[old].iter().fold(u8::MAX, |all, here| all & here);
            for style in [
                Style::Bold,
                Style::Italic,
                Style::Underline,
                Style::Code,
                Style::Highlight,
            ] {
                if common & (1 << style as u8) != 0 {
                    edits.push(Edit::Format {
                        start: new.start,
                        end: new.end,
                        style,
                        enabled: true,
                    });
                }
            }
        }
    }
    edits
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DeviceId;
    use fsync_document::Replica;

    fn change(base: &Replica, owner: u8, cursor: Option<&Frontier>, ops: &[Edit]) -> Replica {
        base.edit(DeviceId([owner; 16]), None, cursor, ops)
            .unwrap()
            .map_or_else(|| base.clone(), |v| v.replica)
    }

    fn example() -> Replica {
        change(
            &Replica::default(),
            1,
            None,
            &[
                Edit::Splice {
                    at: 0,
                    delete: 0,
                    insert: "Work 🗂 agreed".into(),
                },
                Edit::Format {
                    start: 0,
                    end: 4,
                    style: Style::Bold,
                    enabled: true,
                },
                Edit::Field {
                    key: "owner".into(),
                    value: Some("Alex".into()),
                },
                Edit::InsertItem {
                    at: 0,
                    value: "First".into(),
                },
            ],
        )
    }

    #[test]
    fn text_save_leaves_remote_and_structured_edits_alone() {
        let original = example();
        let base = original.content();
        assert!(changes(base, &base.text()).is_empty());
        let other = change(
            &original,
            2,
            None,
            &[
                Edit::Field {
                    key: "owner".into(),
                    value: Some("Sam".into()),
                },
                Edit::InsertItem {
                    at: 0,
                    value: "Web".into(),
                },
                Edit::Splice {
                    at: 0,
                    delete: 0,
                    insert: "Remote ".into(),
                },
            ],
        );
        let merged = change(
            &other,
            3,
            Some(&base.frontier),
            &changes(base, "Work 📎 agreed today"),
        );
        let got = merged.content();
        assert_eq!(got.text(), "Remote Work 📎 agreed today");
        assert!(
            got.runs
                .iter()
                .any(|r| r.text.contains("Work") && r.styles.contains(&Style::Bold))
        );
        assert_eq!(got.items, ["Web", "First"]);
        assert_eq!(got.fields["owner"], "Sam");
    }

    #[test]
    fn replacement_keeps_marks_and_empty_file_keeps_the_structured_data() {
        let original = example();
        let edited = change(
            &original,
            2,
            None,
            &changes(original.content(), "Plan 🗂 agreed"),
        );
        assert_eq!(edited.content().text(), "Plan 🗂 agreed");
        assert_eq!(edited.content().runs[0].styles, [Style::Bold]);
        let cleared = change(&edited, 3, None, &changes(edited.content(), ""));
        assert!(cleared.content().text().is_empty());
        assert_eq!(cleared.content().items, ["First"]);
        assert_eq!(cleared.content().fields["owner"], "Alex");
    }
}
