//! Restore nearby horizontal fragments without rearranging separate rows or columns.
use serde_json::Value;

#[derive(Clone, Copy)]
struct Fragment<'a> {
    text: &'a str,
    left: i64,
    right: i64,
    top: i64,
    bottom: i64,
}

impl<'a> Fragment<'a> {
    fn parse(item: &Value, text: &'a str) -> Option<Self> {
        let points = item["box"].as_array()?;
        if points.len() != 4 || text.chars().any(|c| matches!(c, '\u{0590}'..='\u{08ff}' | '\u{fb1d}'..='\u{fdff}' | '\u{fe70}'..='\u{feff}')) {
            return None;
        }
        let mut xy = [(0, 0); 4];
        for (slot, point) in xy.iter_mut().zip(points) {
            let [x, y] = point.as_array()?.as_slice() else {
                return None;
            };
            *slot = (
                i64::from(u32::try_from(x.as_u64()?).ok()?),
                i64::from(u32::try_from(y.as_u64()?).ok()?),
            );
        }
        let [(x0, y0), (x1, y1), (x2, y2), (x3, y3)] = xy;
        let left = x0.min(x3);
        let right = x1.max(x2);
        let top = y0.min(y1);
        let bottom = y2.max(y3);
        let height = bottom - top;
        if height <= 0
            || right - left < height / 2
            || x1 <= x0
            || x2 <= x3
            || y2 <= y1
            || y3 <= y0
            || (y1 - y0).abs().max((y2 - y3).abs()) * 3 > height
        {
            return None;
        }
        Some(Self {
            text,
            left,
            right,
            top,
            bottom,
        })
    }

    fn same_row(self, other: Self) -> bool {
        let overlap = self.bottom.min(other.bottom) - self.top.max(other.top);
        overlap * 2 >= (self.bottom - self.top).max(other.bottom - other.top)
    }
}

fn flush(row: &mut Vec<Fragment<'_>>, lines: &mut Vec<String>) {
    if row.is_empty() {
        return;
    }
    if row.len() == 1 {
        lines.push(row[0].text.to_owned());
        row.clear();
        return;
    }
    let mut ordered = row.clone();
    ordered.sort_by_key(|part| part.left);
    let nearby = ordered.windows(2).all(|pair| {
        let a = pair[0];
        let b = pair[1];
        let gap = b.left - a.right;
        let height = (a.bottom - a.top).min(b.bottom - b.top);
        gap >= 0 && gap <= height
    });
    if nearby {
        let mut line = String::new();
        for part in ordered {
            if line.ends_with(|c: char| c.is_ascii_alphanumeric())
                && part.text.starts_with(|c: char| c.is_ascii_alphanumeric())
            {
                line.push(' ');
            }
            line.push_str(part.text);
        }
        lines.push(line);
    } else {
        lines.extend(row.iter().map(|part| part.text.to_owned()));
    }
    row.clear();
}

pub(super) fn assemble(items: &[Value]) -> String {
    let mut row = Vec::<Fragment<'_>>::new();
    let mut lines = Vec::new();
    for item in items {
        let Some(text) = item["text"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(part) = Fragment::parse(item, text) else {
            flush(&mut row, &mut lines);
            lines.push(text.to_owned());
            continue;
        };
        if row.first().is_some_and(|anchor| !anchor.same_row(part)) {
            flush(&mut row, &mut lines);
        }
        row.push(part);
    }
    flush(&mut row, &mut lines);
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn restore_nearby_horizontal_fragments_with_different_baselines() {
        let right = json!({"text":" 123456","box":[[390,40],[633,40],[633,89],[390,89]]});
        let left = json!({"text":"ClipboardX","box":[[39,37],[377,35],[377,100],[39,101]]});
        assert_eq!(
            assemble(&[right.clone(), left.clone()]),
            "ClipboardX 123456"
        );
        assert_eq!(assemble(&[left, right]), "ClipboardX 123456");
    }
    fn part(x: u32, y: u32, t: &str) -> Value {
        json!({"text":t,"box":[[x,y],[x+30,y],[x+30,y+20],[x,y+20]]})
    }
    #[test]
    fn preserve_columns_separate_lines_and_unlocated_fragments() {
        for first in [
            part(150, 0, "B"),
            part(20, 0, "B"),
            part(32, 20, "B"),
            json!({"text":"B","box":[[0,0]]}),
            json!({"text":"B","box":[[-1,4],[2,4],[2,5],[-1,5]]}),
        ] {
            assert_eq!(assemble(&[first, part(0, 0, "A")]), "B\nA");
        }
        assert_eq!(
            assemble(&[part(32, 0, "B"), json!({"text":"C"}), part(0, 0, "A")]),
            "B\nC\nA"
        );
        assert_eq!(
            assemble(&[part(32, 0, "\u{05d1}"), part(0, 0, "\u{05d0}")]),
            "\u{05d1}\n\u{05d0}"
        );
    }
    #[test]
    fn cjk_fragments_remain_contiguous() {
        assert_eq!(
            assemble(&[part(32, 0, "\u{6587}"), part(0, 0, "\u{4e2d}")]),
            "\u{4e2d}\u{6587}"
        );
    }
}
