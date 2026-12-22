use std::collections::BTreeMap;

pub(super) const MAX_MARKS: u8 = 8;

#[derive(Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Off,
    Selecting,
    Editing(u8),
    Sending(Option<u8>),
}

#[derive(Default)]
pub(super) struct AnnotationSession {
    phase: Phase,
    marks: BTreeMap<u8, Mark>,
    reselect: Option<u8>,
}

pub(super) struct Mark {
    pub(super) bounds: Option<[i32; 4]>,
    pub(super) hit_id: u64,
    // None until the first edit is saved, distinct from a saved empty comment.
    pub(super) comment: Option<String>,
}

impl AnnotationSession {
    pub(super) fn active(&self) -> bool {
        self.phase != Phase::Off
    }

    pub(super) fn activate(&mut self) {
        self.phase = Phase::Selecting;
    }

    pub(super) fn editing(&self) -> Option<u8> {
        match self.phase {
            Phase::Editing(pin) | Phase::Sending(Some(pin)) => Some(pin),
            _ => None,
        }
    }

    pub(super) fn sending(&self) -> bool {
        matches!(self.phase, Phase::Sending(_))
    }

    pub(super) fn start_send(&mut self) {
        if self.active() {
            self.phase = Phase::Sending(self.editing());
        }
    }

    pub(super) fn end_send(&mut self) {
        if let Phase::Sending(editing) = self.phase {
            self.phase = editing.map_or(Phase::Selecting, Phase::Editing);
        }
    }

    pub(super) fn marks(&self) -> &BTreeMap<u8, Mark> {
        &self.marks
    }

    pub(super) fn reselecting(&self) -> Option<u8> {
        self.reselect
    }

    pub(super) fn reselect(&mut self, pin: u8) -> bool {
        if self.phase != Phase::Selecting
            || !self
                .marks
                .get(&pin)
                .is_some_and(|mark| mark.bounds.is_none())
        {
            return false;
        }
        self.reselect = Some(pin);
        true
    }

    pub(super) fn remove(&mut self, pin: u8) -> bool {
        if self.phase != Phase::Selecting || self.marks.remove(&pin).is_none() {
            return false;
        }
        if self.reselect == Some(pin) {
            self.reselect = None;
        }
        true
    }

    pub(super) fn next_pin(&self) -> Option<u8> {
        self.reselect
            .or_else(|| (1..=MAX_MARKS).find(|n| !self.marks.contains_key(n)))
    }

    // Returns true when the existing note should be kept without reopening the editor.
    pub(super) fn pin(&mut self, pin: u8, bounds: [i32; 4], hit_id: u64) -> bool {
        let mark = self.marks.entry(pin).or_insert_with(|| Mark {
            bounds: None,
            hit_id,
            comment: None,
        });
        mark.bounds = Some(bounds);
        mark.hit_id = hit_id;
        let replaced = self.reselect == Some(pin);
        if replaced {
            self.reselect = None;
        }
        replaced
    }

    pub(super) fn reflow(&mut self, pins: &[u8], bounds: &[Option<[i32; 4]>]) -> bool {
        // Cancel can remove a new mark while its reflow request is in flight.
        if bounds.len() != pins.len()
            || !self
                .marks
                .keys()
                .eq(pins.iter().filter(|pin| self.marks.contains_key(*pin)))
        {
            return false;
        }
        for (&pin, bounds) in pins.iter().zip(bounds) {
            if let Some(mark) = self.marks.get_mut(&pin) {
                mark.bounds = *bounds;
                if bounds.is_some() && self.reselect == Some(pin) {
                    self.reselect = None;
                }
            }
        }
        true
    }

    pub(super) fn start_edit(&mut self, pin: u8) -> Option<String> {
        if self.phase != Phase::Selecting {
            return None;
        }
        let comment = self.marks.get(&pin)?.comment.clone().unwrap_or_default();
        self.phase = Phase::Editing(pin);
        Some(comment)
    }

    pub(super) fn end_edit(&mut self, saved: Option<&str>) -> bool {
        let Phase::Editing(pin) = self.phase else {
            return false;
        };
        self.phase = Phase::Selecting;
        if let Some(draft) = saved {
            self.marks.get_mut(&pin).unwrap().comment = Some(draft.trim().to_owned());
        } else if self.marks[&pin].comment.is_none() {
            self.remove(pin);
        }
        true
    }

    pub(super) fn notes(&self, editor: &str) -> Result<Vec<(u8, String)>, &'static str> {
        if self.reselect.is_some() || self.marks.values().any(|mark| mark.bounds.is_none()) {
            return Err("Reselect missing markers before sending.");
        }
        let editing = self.editing();
        let notes: Vec<_> = self
            .marks
            .iter()
            .map(|(&pin, mark)| {
                let comment = if editing == Some(pin) {
                    editor.trim()
                } else {
                    mark.comment.as_deref().unwrap_or_default()
                };
                (pin, comment.to_owned())
            })
            .collect();
        if notes.is_empty() || notes.iter().any(|(_, comment)| comment.trim().is_empty()) {
            return Err("Add a comment to every marker before sending.");
        }
        Ok(notes)
    }

    #[cfg(test)]
    pub(super) fn seed(&mut self, pin: u8, mark: Mark) {
        self.marks.insert(pin, mark);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_survives_retry_and_missing_pin_reselection() {
        let mut session = AnnotationSession::default();
        assert!(!session.active());
        session.activate();
        assert_eq!(session.next_pin(), Some(1));
        assert!(!session.pin(1, [0, 0, 10, 10], 1));
        assert_eq!(session.start_edit(1).as_deref(), Some(""));
        assert!(session.notes("  \n").is_err());
        assert_eq!(session.notes(" draft ").unwrap(), [(1, "draft".into())]);
        session.start_send();
        assert!(session.sending());
        assert!(!session.end_edit(None));
        session.end_send();
        assert_eq!(session.editing(), Some(1));
        assert_eq!(session.notes("retry").unwrap(), [(1, "retry".into())]);
        assert!(session.end_edit(Some("retry")));
        assert!(session.reflow(&[1], &[None]));
        assert!(session.notes("").is_err());
        assert!(session.reselect(1));
        assert_eq!(session.next_pin(), Some(1));
        assert!(session.pin(1, [0, 0, 20, 20], 2));
        assert_eq!(session.notes("").unwrap(), [(1, "retry".into())]);
        assert!(session.remove(1));
        assert_eq!(session.next_pin(), Some(1));
    }

    #[test]
    fn cancel_discards_new_pins_but_not_saved_comments() {
        let mut session = AnnotationSession::default();
        session.activate();
        session.pin(1, [0, 0, 10, 10], 1);
        session.start_edit(1);
        assert!(session.notes("unsent draft").is_ok());
        assert!(session.end_edit(None));
        assert!(session.marks().is_empty());
        assert!(session.reflow(&[1], &[Some([20, 20, 10, 10])]));
        assert!(session.marks().is_empty());
        assert_eq!(session.next_pin(), Some(1));

        session.pin(1, [10, 10, 10, 10], 2);
        session.start_edit(1);
        assert!(session.end_edit(Some("original")));
        assert_eq!(session.start_edit(1).as_deref(), Some("original"));
        assert_eq!(session.notes("retry").unwrap(), [(1, "retry".into())]);
        assert!(session.end_edit(None));
        assert_eq!(session.notes("").unwrap(), [(1, "original".into())]);
        assert_eq!(session.marks()[&1].hit_id, 2);
        assert_eq!(session.next_pin(), Some(2));

        session.pin(2, [20, 20, 10, 10], 3);
        session.start_edit(2);
        assert!(session.end_edit(None));
        assert!(session.reflow(&[1, 2], &[Some([30, 20, 10, 10]), None]));
        assert_eq!(session.marks()[&1].bounds, Some([30, 20, 10, 10]));
        assert_eq!(session.next_pin(), Some(2));

        session.pin(2, [20, 20, 10, 10], 4);
        session.start_edit(2);
        assert!(session.end_edit(Some(" ")));
        assert_eq!(session.start_edit(2).as_deref(), Some(""));
        assert!(session.end_edit(None));
        assert_eq!(session.marks()[&2].comment.as_deref(), Some(""));
    }
}
