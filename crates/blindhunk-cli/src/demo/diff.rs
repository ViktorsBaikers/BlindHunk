use similar::{DiffTag, TextDiff};

use crate::fixture::Source;

/// One isolated, independently revertible part of the base to `changed` edit.
pub struct Unit {
    pub label: String,
    pub line: u32,
    pub reverted: Source,
}

/// How many units `rollback_units` would build, counted from the diff alone (no text is copied).
pub fn unit_count(base: &Source, changed: &Source) -> usize {
    TextDiff::from_lines(&base.text, &changed.text)
        .ops()
        .iter()
        .filter(|op| op.tag() != DiffTag::Equal)
        .map(|op| {
            if op.old_range().len() == op.new_range().len() {
                op.old_range().len()
            } else {
                1
            }
        })
        .sum()
}

/// ASM-003: a hunk with equal removed and added line counts splits into positional line pairs;
/// any other hunk is one unit. Each unit carries `changed` with only that unit put back to base.
pub fn rollback_units(base: &Source, changed: &Source, path: &str) -> Vec<Unit> {
    let diff = TextDiff::from_lines(&base.text, &changed.text);
    let old: Vec<&str> = base.text.lines().collect();
    let new: Vec<&str> = changed.text.lines().collect();
    let mut units = Vec::new();
    for op in diff.ops().iter().filter(|op| op.tag() != DiffTag::Equal) {
        let (o, n) = (op.old_range(), op.new_range());
        let spans: Vec<_> = if o.len() == n.len() {
            (0..o.len())
                .map(|k| (o.start + k..o.start + k + 1, n.start + k..n.start + k + 1))
                .collect()
        } else {
            vec![(o, n)]
        };
        for (o, n) in spans {
            let mut lines = new[..n.start].to_vec();
            lines.extend(&old[o]);
            lines.extend(&new[n.end..]);
            let line = (n.start + 1).min(new.len().max(1)) as u32;
            let label = if n.len() > 1 {
                format!("{path}:{line}-{}", n.end)
            } else {
                format!("{path}:{line}")
            };
            units.push(Unit {
                label,
                line,
                reverted: Source {
                    name: format!("{}-revert-{}", changed.name, units.len() + 1),
                    path: changed.path.clone(),
                    text: lines.join("\n") + "\n",
                },
            });
        }
    }
    units
}

pub fn suite_diff(old: &Source, new: &Source, path: &str) -> String {
    TextDiff::from_lines(&old.text, &new.text)
        .unified_diff()
        .context_radius(1)
        .header(
            &format!("{path} ({})", old.name),
            &format!("{path} ({})", new.name),
        )
        .to_string()
}
