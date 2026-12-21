/// Output segment emitted by [`ThinkTagParser`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThinkSegment {
    Reasoning(String),
    Content(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Content,
    Reasoning,
}

/// Streaming finite-state parser separating inline `<think>...</think>` reasoning blocks
/// from formal assistant content across arbitrary UTF-8 chunk boundaries.
#[derive(Debug, Clone)]
pub struct ThinkTagParser {
    open_tag: String,
    close_tag: String,
    state: State,
    tail: String,
}

impl Default for ThinkTagParser {
    fn default() -> Self {
        Self::new()
    }
}

impl ThinkTagParser {
    pub fn new() -> Self {
        Self::with_tags("<think>", "</think>")
    }

    pub fn with_tags(open_tag: impl Into<String>, close_tag: impl Into<String>) -> Self {
        Self {
            open_tag: open_tag.into(),
            close_tag: close_tag.into(),
            state: State::Content,
            tail: String::new(),
        }
    }

    /// Feed the next UTF-8 text chunk and emit all finalized [`ThinkSegment`] items.
    pub fn push_str(&mut self, input: &str) -> Vec<ThinkSegment> {
        if input.is_empty() {
            return Vec::new();
        }
        if self.open_tag.is_empty() || self.close_tag.is_empty() {
            return vec![ThinkSegment::Content(input.to_owned())];
        }

        let mut buf = std::mem::take(&mut self.tail);
        buf.push_str(input);

        let mut out = Vec::new();
        let mut cursor = 0usize;

        while cursor < buf.len() {
            let rem = &buf[cursor..];
            let target = match self.state {
                State::Content => self.open_tag.as_str(),
                State::Reasoning => self.close_tag.as_str(),
            };

            if let Some(pos) = rem.find(target) {
                emit(&mut out, self.state, &rem[..pos]);
                cursor += pos + target.len();
                self.state = match self.state {
                    State::Content => State::Reasoning,
                    State::Reasoning => State::Content,
                };
            } else {
                let keep = longest_suffix_prefix(rem, target);
                let safe_end = rem.len() - keep;
                emit(&mut out, self.state, &rem[..safe_end]);
                self.tail.push_str(&rem[safe_end..]);
                break;
            }
        }

        out
    }

    /// Flush any buffered tail bytes at end-of-stream.
    pub fn finish(&mut self) -> Vec<ThinkSegment> {
        let mut out = Vec::new();
        let tail = std::mem::take(&mut self.tail);
        emit(&mut out, self.state, &tail);
        self.state = State::Content;
        out
    }
}

fn emit(out: &mut Vec<ThinkSegment>, state: State, text: &str) {
    if text.is_empty() {
        return;
    }
    match (out.last_mut(), state) {
        (Some(ThinkSegment::Content(prev)), State::Content)
        | (Some(ThinkSegment::Reasoning(prev)), State::Reasoning) => prev.push_str(text),
        (_, State::Content) => out.push(ThinkSegment::Content(text.to_owned())),
        (_, State::Reasoning) => out.push(ThinkSegment::Reasoning(text.to_owned())),
    }
}

fn longest_suffix_prefix(text: &str, tag: &str) -> usize {
    let max_len = text.len().min(tag.len().saturating_sub(1));
    for (idx, _) in tag.char_indices().rev() {
        if idx > 0 && idx <= max_len && text.ends_with(&tag[..idx]) {
            return idx;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_chunks(chunks: &[&str]) -> Vec<ThinkSegment> {
        let mut p = ThinkTagParser::new();
        let mut all = Vec::new();
        for c in chunks {
            for seg in p.push_str(c) {
                match (all.last_mut(), &seg) {
                    (Some(ThinkSegment::Content(a)), ThinkSegment::Content(b))
                    | (Some(ThinkSegment::Reasoning(a)), ThinkSegment::Reasoning(b)) => {
                        a.push_str(b);
                    }
                    _ => all.push(seg),
                }
            }
        }
        for seg in p.finish() {
            match (all.last_mut(), &seg) {
                (Some(ThinkSegment::Content(a)), ThinkSegment::Content(b))
                | (Some(ThinkSegment::Reasoning(a)), ThinkSegment::Reasoning(b)) => {
                    a.push_str(b);
                }
                _ => all.push(seg),
            }
        }
        all
    }

    #[test]
    fn splits_inline_think_tags_across_arbitrary_chunk_boundaries() {
        let out = run_chunks(&[
            "Pre ", "<th", "ink>step 1 ", "step 2</thi", "nk>Final answer.",
        ]);
        assert_eq!(
            out,
            vec![
                ThinkSegment::Content("Pre ".into()),
                ThinkSegment::Reasoning("step 1 step 2".into()),
                ThinkSegment::Content("Final answer.".into()),
            ]
        );
    }

    #[test]
    fn flushes_unclosed_think_as_reasoning_and_partial_open_tag_as_content() {
        let unclosed = run_chunks(&["<think>half thought"]);
        assert_eq!(unclosed, vec![ThinkSegment::Reasoning("half thought".into())]);

        let partial = run_chunks(&["value <thi"]);
        assert_eq!(partial, vec![ThinkSegment::Content("value <thi".into())]);
    }
}
