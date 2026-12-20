/// Where each line of a file starts, to turn a 1-indexed line and
/// Unicode-scalar column into the byte its syntax tree is addressed by.
pub struct LineStarts<'a> {
    pub content: &'a str,
    starts: Vec<usize>,
}

impl<'a> LineStarts<'a> {
    pub fn new(content: &'a str) -> Self {
        let starts = std::iter::once(0)
            .chain(content.match_indices('\n').map(|(newline, _)| newline + 1))
            .collect();
        Self { content, starts }
    }

    /// The byte at `column` of `line`, or the end of the line one past its
    /// last character; `None` past that.
    pub fn byte(&self, line: u32, column: u32) -> Option<usize> {
        let start = *self.starts.get(line.checked_sub(1)? as usize)?;
        let rest = &self.content[start..];
        let text = &rest[..rest.find('\n').unwrap_or(rest.len())];
        text.char_indices()
            .map(|(byte, _)| byte)
            .chain([text.len()])
            .nth(column.checked_sub(1)? as usize)
            .map(|byte| start + byte)
    }
}
