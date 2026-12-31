//! Timed LRC lines. Times are milliseconds on the media timeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub at: i64,
    pub text: String,
}
pub type Key = (String, String, i64);

fn timestamp(s: &str) -> Option<i64> {
    let (m, rest) = s.split_once(':')?;
    let (sec, frac) = rest.split_once('.').unwrap_or((rest, ""));
    if m.is_empty() || sec.is_empty() || frac.len() > 3 || !m.bytes().chain(sec.bytes()).chain(frac.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (m, sec) = (m.parse::<i64>().ok()?, sec.parse::<i64>().ok()?);
    if sec >= 60 || m > 10000 { return None; }
    let ms = if frac.is_empty() { 0 } else { frac.parse::<i64>().ok()? * 10i64.pow(3 - frac.len() as u32) };
    Some(m * 60000 + sec * 1000 + ms)
}

pub fn parse(lrc: &str) -> Vec<Line> {
    let offset = lrc.lines().find_map(|l| l.trim().strip_prefix("[offset:")?.strip_suffix(']')?.trim().parse::<i64>().ok()).unwrap_or(0).clamp(-60000, 60000);
    let mut lines = vec![];
    for raw in lrc.lines() {
        let mut rest = raw.trim().trim_start_matches('\u{feff}');
        let mut times = vec![];
        while let Some((tag, tail)) = rest.strip_prefix('[').and_then(|s| s.split_once(']')) {
            let Some(t) = timestamp(tag) else { break };
            times.push(t);
            rest = tail;
        }
        let text = rest.trim();
        if text.is_empty() { continue; }
        for t in times {
            lines.push(Line { at: (t - offset).max(0), text: text.to_owned() });
        }
    }
    lines.sort_by_key(|l| l.at);
    lines.dedup();
    lines
}

pub fn current(lines: &[Line], ms: i64) -> Option<usize> {
    lines.partition_point(|l| l.at <= ms).checked_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timestamps_offsets_and_repeats() {
        let l = parse("[ar:Example]\n[offset:100]\n[00:01.2][00:03.045]one\n[00:05]two\n[00:99]bad");
        assert_eq!(l.iter().map(|l| l.at).collect::<Vec<_>>(), [1100, 2945, 4900]);
        assert_eq!(current(&l, 1099), None);
        assert_eq!(current(&l, 2945), Some(1));
        assert_eq!(current(&l, 99999), Some(2));
    }
}
