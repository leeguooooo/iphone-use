//! Compact text for what a model reads after `phone_elements` and an observed
//! action: one line per row instead of the daemon's JSON. Measured against
//! callstack/agent-device on Settings: its text snapshot was 575 B where our
//! JSON was ~10 KB, for the same screen. The structured JSON still rides along
//! as MCP `structuredContent` for programs; only the text a model reads shrinks.

use serde_json::Value;

/// Evidence is deliberately separate from the UI dump: a native ACK is not
/// application success. Recovery is a fixed strategy, never parsed hint text.
fn receipt_lines(json: &Value, out: &mut Vec<String>) {
    if let Some(evidence) = json.get("action_evidence") {
        let delivery = evidence.pointer("/delivery/status").and_then(Value::as_str).unwrap_or("unavailable");
        let verified = evidence.pointer("/postcondition/status").and_then(Value::as_str).unwrap_or("unavailable");
        out.push(format!("receipt: delivery={delivery}, postcondition={verified}; business outcome unverified"));
    }
    if let Some(recovery) = json.pointer("/recovery/action") {
        if let Some(strategy) = recovery.get("next_step").and_then(Value::as_str) {
            out.push(format!("recovery: {strategy}; retry_allowed={}", recovery.get("retry_allowed").and_then(Value::as_bool).unwrap_or(false)));
        }
    }
}

/// Rows listed by label in the off-screen summary before it says "…".
const OFFSCREEN_LABELS: usize = 5;
/// Longest label printed before it is cut.
const LABEL_CHARS: usize = 80;

/// Presentation limits only: the daemon's snapshot and full structured rows
/// stay intact. Apply after decoration filtering so useful controls get room.
const SCREEN_ROW_LIMIT: usize = 200;
const SCREEN_ROW_BYTES: usize = 32 * 1024;

#[derive(Default)]
struct RowBudget {
    rows: usize,
    bytes: usize,
    omitted: usize,
}

impl RowBudget {
    fn push(&mut self, line: String, out: &mut Vec<String>) {
        if self.rows >= SCREEN_ROW_LIMIT || self.bytes + line.len() + 1 > SCREEN_ROW_BYTES {
            self.omitted += 1;
        } else {
            self.rows += 1;
            self.bytes += line.len() + 1;
            out.push(line);
        }
    }

    fn finish(self, out: &mut Vec<String>) {
        if self.omitted > 0 {
            out.push(format!(
                "({} rows omitted by text budget; this is a partial view, not evidence of absence or list completion. Use phone_elements query/limit to narrow the read; original element indexes still apply.)",
                self.omitted
            ));
        }
    }
}

fn row_index(row: &Value, position: usize) -> u64 {
    row.get("index").and_then(Value::as_u64).unwrap_or(position as u64)
}

fn text(value: &Value, key: &str) -> Option<String> {
    match value.get(key)? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn clip(label: &str) -> String {
    let mut out: String = label.chars().take(LABEL_CHARS).collect();
    if label.chars().count() > LABEL_CHARS {
        out.push('…');
    }
    out
}

/// `#4 [Button] "通用" id=… value=… focused disabled`. The identifier is
/// printed only when the label cannot tell the row apart (empty, or shared
/// with another row): it is in the structured content either way.
fn row_line(index: u64, row: &Value, show_id: bool) -> String {
    row_line_with_ids(index, row, show_id, false)
}

fn row_line_with_ids(index: u64, row: &Value, show_id: bool, full_id: bool) -> String {
    let kind = text(row, "kind").unwrap_or_default();
    let label = text(row, "label").unwrap_or_default();
    let mut line = format!("#{index} [{kind}] \"{}\"", clip(&label));
    if let Some(id) = text(row, "identifier")
        .filter(|id| full_id || ((show_id || label.is_empty()) && *id != label && !generated_id(id)))
    {
        line.push_str(&format!(" id={}", if full_id { id } else { clip(&id) }));
    }
    if let Some(value) = text(row, "value").filter(|value| *value != label) {
        line.push_str(&format!(" value={}", clip(&value)));
    }
    if row.get("value_truncated")==Some(&Value::Bool(true)){line.push_str(" value_truncated");}
    if text(row, "placeholder").is_some() && text(row, "value").is_none() {
        line.push_str(&format!(
            " placeholder={}",
            clip(&text(row, "placeholder").unwrap_or_default())
        ));
    }
    if row.get("focused") == Some(&Value::Bool(true)) {
        line.push_str(" focused");
    }
    if row.get("enabled") == Some(&Value::Bool(false)) {
        line.push_str(" disabled");
    }
    if row.get("selected") == Some(&Value::Bool(true)) {
        line.push_str(" selected");
    }
    if let Some(overlay) = text(row, "overlay") {
        line.push_str(&format!(" overlay={overlay}"));
    }
    if let Some(bounds) = row.get("normalized_bounds").and_then(Value::as_array) {
        if let Some(numbers) = bounds.iter().map(Value::as_f64).collect::<Option<Vec<_>>>().filter(|n| n.len()==4) {
            line.push_str(&format!(" bounds=[{:.4},{:.4},{:.4},{:.4}]",numbers[0],numbers[1],numbers[2],numbers[3]));
        }
    }
    line
}

/// Coordinates are scaled from the daemon's reported viewport, never pixels
/// guessed from a screenshot. Keep complete row indexes and original bounds.
fn rows_with_normalized_bounds(rows: &[Value], json: &Value) -> Vec<Value> {
    let screen = json.get("screen");
    let dimensions = screen.and_then(|screen| Some((
        screen.get("width")?.as_f64()?, screen.get("height")?.as_f64()?)));
    let counts = label_counts(rows.iter());
    rows.iter().map(|row| {
        let mut row = row.clone();
        let Some(object) = row.as_object_mut() else { return row; };
        object.remove("normalized_bounds");
        let label = object.get("label").and_then(Value::as_str).unwrap_or("");
        if counts.get(label).copied().unwrap_or(0) < 2 { return row; }
        let Some((sw, sh)) = dimensions.filter(|(w,h)| w.is_finite() && h.is_finite() && *w>0.0 && *h>0.0) else { return row; };
        let Some(rect) = object.get("rect").and_then(Value::as_array).filter(|rect| rect.len()==4) else { return row; };
        let Some(rect) = rect.iter().map(Value::as_f64).collect::<Option<Vec<_>>>()
            .filter(|rect| rect.iter().all(|n| n.is_finite()) && rect[2]>0.0 && rect[3]>0.0) else { return row; };
        let bounds = [rect[0]/sw, rect[1]/sh, rect[2]/sw, rect[3]/sh];
        if bounds.iter().all(|n| n.is_finite()) {
            object.insert("normalized_bounds".into(), serde_json::json!(bounds));
        }
        row
    }).collect()
}

pub fn add_normalized_bounds(json: &mut Value) {
    let Some(rows) = json.get("elements").and_then(Value::as_array) else { return; };
    let rows = rows_with_normalized_bounds(rows, json);
    json["elements"] = Value::Array(rows);
}

/// Kinds a person taps; their label already names the text and icons inside.
const TAPPABLE: &[&str] = &[
    "Button",
    "Cell",
    "Link",
    "Switch",
    "Slider",
    "TextField",
    "SecureTextField",
    "SearchField",
    "TextView",
    "Tab",
    "MenuItem",
    "SegmentedControl",
    "Stepper",
];

/// Auto-generated identifiers (UUIDs, long dotted paths) name nothing a model
/// can use; the structured content still carries them.
fn generated_id(id: &str) -> bool {
    let uuid_like = id
        .split(|c: char| !c.is_ascii_hexdigit())
        .any(|part| part.len() >= 8)
        && id.matches('-').count() >= 4;
    id.chars().count() > 48 || uuid_like
}

/// Containers that lay rows out: a list, a scroll bar, a toolbar strip.
/// Their rows still carry the controls inside them.
const LAYOUT_KINDS: &[&str] = &[
    "Other",
    "CollectionView",
    "Table",
    "ScrollView",
    "Toolbar",
    "Window",
];

/// An SF Symbol name such as `chevron.forward`: decoration, not content.
fn symbol_name(label: &str) -> bool {
    !label.is_empty()
        && label.contains('.')
        && label
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.')
}

/// Rows a model gains nothing from, given the row after it and the tappable
/// rows it sits inside: text or an icon repeating its button's label, an SF
/// Symbol, an unlabeled wrapper cell around a labeled control.
fn is_noise(row: &Value, next: Option<&Value>, tappable_ancestors: &[(u64, String)]) -> bool {
    let kind = text(row, "kind").unwrap_or_default();
    let label = text(row, "label").unwrap_or_default();
    if TAPPABLE.contains(&kind.as_str()) {
        let depth = row.get("depth").and_then(Value::as_u64).unwrap_or(0);
        let wraps_next = next.is_some_and(|next| {
            next.get("depth").and_then(Value::as_u64).unwrap_or(0) > depth
                && !text(next, "label").unwrap_or_default().is_empty()
        });
        return label.is_empty() && kind == "Cell" && wraps_next;
    }
    if symbol_name(&label) || LAYOUT_KINDS.contains(&kind.as_str()) {
        return true;
    }
    if label.is_empty() {
        return false;
    }
    tappable_ancestors
        .last()
        .is_some_and(|(_, outer)| outer.contains(label.as_str()))
}

fn label_counts<'a>(
    rows: impl Iterator<Item = &'a Value>,
) -> std::collections::HashMap<String, usize> {
    let mut counts = std::collections::HashMap::new();
    // Controls only: telling controls apart is what an id is for here.
    for row in rows {
        let tappable = TAPPABLE.contains(&text(row, "kind").unwrap_or_default().as_str());
        if let Some(label) = text(row, "label").filter(|_| tappable) {
            *counts.entry(label).or_insert(0) += 1;
        }
    }
    counts
}

fn shared_label(row: &Value, counts: &std::collections::HashMap<String, usize>) -> bool {
    text(row, "label").is_some_and(|label| counts.get(&label).copied().unwrap_or(0) > 1)
}

/// Plain text (not a control) saying what an earlier line already said: a
/// page title repeated under its navigation bar.
fn repeated_text(row: &Value, printed: &std::collections::HashSet<String>) -> bool {
    let kind = text(row, "kind").unwrap_or_default();
    !TAPPABLE.contains(&kind.as_str())
        && text(row, "label").is_some_and(|label| printed.contains(&label))
}

fn is_hidden(row: &Value) -> bool {
    row.get("visible") == Some(&Value::Bool(false))
}

/// Rows of a whole tree: visible rows one per line, hidden ones summarized,
/// decoration (repeated text, icons, wrapper cells) left out. Indexes stay
/// the daemon's, so `#N` is still the element to tap.
fn rows_block(rows: &[Value], out: &mut Vec<String>) {
    rows_block_with_hidden(rows, out, false);
}

fn rows_block_with_hidden(rows: &[Value], out: &mut Vec<String>, include_hidden: bool) {
    let mut budget = RowBudget::default();
    let mut hidden = Vec::new();
    let mut omitted = 0;
    let counts = label_counts(rows.iter());
    let mut printed: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Tappable rows enclosing the current one: (depth, label).
    let mut ancestors: Vec<(u64, String)> = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let depth = row.get("depth").and_then(Value::as_u64).unwrap_or(0);
        while ancestors.last().is_some_and(|(d, _)| *d >= depth) {
            ancestors.pop();
        }
        // A filtered view can skip descendants. Only an adjacent original
        // row can establish that an unlabeled Cell wraps the next control.
        let next = rows.get(index + 1).filter(|next| {
            row_index(next, index + 1) == row_index(row, index) + 1
        });
        let noise = is_noise(row, next, &ancestors);
        let kind = text(row, "kind").unwrap_or_default();
        let label = text(row, "label").unwrap_or_default();
        if TAPPABLE.contains(&kind.as_str()) && !label.is_empty() {
            ancestors.push((depth, label));
        }
        if is_hidden(row) {
            if include_hidden {
                // Explicit expansion keeps even generated/long identifiers.
                // Escape physical line breaks before charging the budget.
                let mut line = row_line_with_ids(row_index(row, index), row, true, true)
                    .replace('\r', "\\r")
                    .replace('\n', "\\n");
                line.push_str(" hidden");
                budget.push(line, out);
            } else {
                hidden.push(text(row, "label").unwrap_or_default());
            }
            continue;
        }
        if noise || repeated_text(row, &printed) {
            omitted += 1;
            continue;
        }
        printed.insert(text(row, "label").unwrap_or_default());
        budget.push(row_line(row_index(row, index), row, shared_label(row, &counts)), out);
    }
    budget.finish(out);
    hidden_summary(&hidden, out);
    if omitted > 0 {
        out.push(format!("({omitted} decorative/layout rows omitted)"));
    }
}

fn hidden_summary(hidden: &[String], out: &mut Vec<String>) {
    if hidden.is_empty() {
        return;
    }
    let named: Vec<String> = hidden
        .iter()
        .filter(|label| !label.is_empty())
        .take(OFFSCREEN_LABELS)
        .map(|label| format!("\"{}\"", clip(label)))
        .collect();
    let more = if hidden.len() > named.len() {
        ", …"
    } else {
        ""
    };
    out.push(format!(
        "({} rows off-screen or not drawn: {}{more})",
        hidden.len(),
        named.join(", ")
    ));
}

/// The blocks around the rows that a model should still see, compactly.
fn extra_blocks(json: &Value, out: &mut Vec<String>) {
    if json.get("read_mode").and_then(Value::as_str)==Some("bounded") {
        out.push(format!("bounded native read: {} · partial view; missing rows do not prove absence or uniqueness",json.get("read_limits").unwrap_or(&Value::Null)));
    }
    let mut partial_view = false;
    for key in ["scope", "filter"] {
        if let Some(block) = json.get(key).filter(|block| block.is_object()) {
            out.push(format!("{key}: {}", bounded_json(block, 2000)));
            partial_view = true;
        }
    }
    if partial_view {
        out.push("Partial view: missing rows do not prove absence or list completion; element indexes refer to the full snapshot.".to_string());
    }
    if let Some(alert) = json.get("alert").filter(|alert| !alert.is_null()) {
        let body = text(alert, "text").unwrap_or_default();
        let buttons = alert
            .get("buttons")
            .and_then(Value::as_array)
            .map(|buttons| {
                buttons
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" | ")
            })
            .unwrap_or_default();
        out.push(format!("alert: \"{}\" buttons: {buttons}", clip(&body)));
    }
    for key in [
        "app_changed",
        "registry",
        "flow_suggestion",
        "agent_focus",
        "batch_hint",
    ] {
        if let Some(block) = json.get(key).filter(|block| !block.is_null()) {
            out.push(format!("{key}: {block}"));
        }
    }
    for key in ["hint", "delta_error"] {
        if let Some(line) = text(json, key) {
            out.push(format!("{key}: {line}"));
        }
    }
    // The daemon's advice already names itself ("no_progress (advice only): …").
    if let Some(line) = text(json, "no_progress") {
        out.push(line);
    }
    if json.get("capture_redacted") == Some(&Value::Bool(true)) {
        out.push("capture_redacted: the app hides this screen from screenshots".to_string());
    }
}

/// `GET /agent/elements` as text, or `None` when the body is not a tree (an
/// error answer keeps its JSON so every field a caller branches on survives).
pub fn elements(json: &Value) -> Option<String> {
    elements_with_hidden(json, false)
}

/// Expand hidden rows on request, within the same row and byte budgets.
pub fn elements_with_hidden(json: &Value, include_hidden: bool) -> Option<String> {
    let rows = json.get("elements")?.as_array()?;
    let snapshot = text(json, "snapshot")?;
    if json.get("error").is_some() {
        return None;
    }
    let mut out = vec![format!(
        "snapshot {snapshot} · {} rows ({})",
        rows.len(), if json.get("action_refs")==Some(&Value::Bool(false)) {"diagnostic indexes; get a complete read before indexed input"} else {"tap: element=#N + snapshot"}
    )];
    if include_hidden && rows.iter().any(is_hidden) {
        out.push("hidden = off-screen or not drawn; scroll into view before acting".into());
    }
    let normalized = rows_with_normalized_bounds(rows, json);
    rows_block_with_hidden(&normalized, &mut out, include_hidden);
    extra_blocks(json, &mut out);
    Some(out.join("\n"))
}

/// An observed action (`?return=delta`) as text: the verdict, then what
/// changed, or the whole tree when there was no baseline. `None` when the
/// body carries no observation (it keeps the daemon's own text).
pub fn observed(json: &Value) -> Option<String> {
    if json.get("ok") != Some(&Value::Bool(true)) {
        return None;
    }
    let snapshot = text(json, "snapshot")?;
    let mut head = format!("ok · snapshot {snapshot}");
    if let Some(settle) = json.get("settle") {
        let reason = text(settle, "reason").unwrap_or_default();
        let waited = text(settle, "waited_ms").unwrap_or_default();
        head.push_str(&format!(" · settle {reason} {waited}ms"));
    }
    if json.get("no_visible_change") == Some(&Value::Bool(true)) {
        head.push_str(" · NO VISIBLE CHANGE (delivery alone does not prove the intended effect; verify before repeating)");
    }
    let no_scroll_progress = json.get("no_scroll_progress") == Some(&Value::Bool(true));
    if no_scroll_progress {
        head.push_str(" · NO SCROLL PROGRESS");
    }
    let mut out = vec![head];
    receipt_lines(json, &mut out);
    if no_scroll_progress {
        out.push("No element in the accessibility tree moved, appeared or disappeared; the only changes were values or numbers redrawn in place (a clock, a counter). The gesture may have reached a boundary, landed in another region, or been blocked by an overlay. Check a screenshot before deciding; do not keep scrolling blindly. This does not mean the list has been fully read.".to_string());
    }
    if let Some(delta) = json.get("delta") {
        let indexed = |key: &str| -> Vec<(u64, Value)> {
            delta
                .get(key)
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| {
                            Some((item.get("index")?.as_u64()?, item.get("element")?.clone()))
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut hidden = Vec::new();
        let mut omitted = 0;
        let mut budget = RowBudget::default();
        // Added and changed rows in tree order, so the decoration rules (text
        // repeating its control, icons, wrapper cells) see their controls.
        let mut rows: Vec<(&str, u64, Value)> = indexed("added")
            .into_iter()
            .map(|(index, row)| ("+", index, row))
            .chain(
                indexed("changed")
                    .into_iter()
                    .map(|(index, row)| ("~", index, row)),
            )
            .collect();
        rows.sort_by_key(|(_, index, _)| *index);
        let counts = label_counts(rows.iter().map(|(_, _, row)| row));
        let mut printed: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut ancestors: Vec<(u64, String)> = Vec::new();
        for (position, (sign, index, row)) in rows.iter().enumerate() {
            let depth = row.get("depth").and_then(Value::as_u64).unwrap_or(0);
            while ancestors.last().is_some_and(|(d, _)| *d >= depth) {
                ancestors.pop();
            }
            let next = rows
                .get(position + 1)
                .filter(|(_, next_index, _)| *next_index == index + 1)
                .map(|(_, _, next)| next);
            let noise = is_noise(row, next, &ancestors);
            let kind = text(row, "kind").unwrap_or_default();
            let label = text(row, "label").unwrap_or_default();
            if TAPPABLE.contains(&kind.as_str()) && !label.is_empty() {
                ancestors.push((depth, label));
            }
            if is_hidden(row) {
                hidden.push(text(row, "label").unwrap_or_default());
            } else if noise || repeated_text(row, &printed) {
                omitted += 1;
            } else {
                printed.insert(text(row, "label").unwrap_or_default());
                budget.push(format!(
                    "{sign} {}",
                    row_line(*index, row, shared_label(row, &counts))
                ), &mut out);
            }
        }
        budget.finish(&mut out);
        hidden_summary(&hidden, &mut out);
        if omitted > 0 {
            out.push(format!("({omitted} decorative rows omitted)"));
        }
        let removed = delta
            .get("removed")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let unchanged = delta.get("unchanged").and_then(Value::as_u64).unwrap_or(0);
        out.push(format!("- {removed} removed · = {unchanged} unchanged"));
        let remaining = indexed("remaining_controls");
        if !remaining.is_empty() {
            out.push("no new control; still on screen:".to_string());
            let counts = label_counts(remaining.iter().map(|(_, row)| row));
            let mut budget = RowBudget::default();
            for (index, row) in &remaining {
                budget.push(format!("= {}", row_line(*index, row, shared_label(row, &counts))), &mut out);
            }
            budget.finish(&mut out);
            if let Some(more) = delta.get("remaining_controls_omitted").and_then(Value::as_u64) {
                out.push(format!("({more} more controls; phone_elements lists them)"));
            }
        }
    } else {
        let rows = json.get("elements").and_then(Value::as_array)?;
        out.push(format!("{} rows (no baseline: whole screen)", rows.len()));
        let normalized = rows_with_normalized_bounds(rows, json);
        rows_block(&normalized, &mut out);
    }
    extra_blocks(json, &mut out);
    Some(out.join("\n"))
}

/// Name each `"kind":"action"` step result after the action it ran
/// (`launch_app`, `text`, `tap_label`…), taken from the request that was
/// sent: the daemon reports every input step as plain `action`, which read
/// as "0 action · 1 pause" for a launch followed by a pause.
pub fn label_action_steps(result: &mut Value, request: &Value) {
    let Some(sent) = request.get("steps").and_then(Value::as_array) else {
        return;
    };
    // A batch refused before its first step answers with no step results;
    // the request still says how many were asked for.
    if let Some(object) = result.as_object_mut() {
        object.insert("requested_steps".to_string(), Value::from(sent.len()));
    }
    let Some(steps) = result.get_mut("steps").and_then(Value::as_array_mut) else {
        return;
    };
    for step in steps {
        if step.get("kind").and_then(Value::as_str) != Some("action") || step.get("action").is_some() {
            continue;
        }
        let Some(index) = step.get("index").and_then(Value::as_u64) else {
            continue;
        };
        let action = sent
            .get(index as usize)
            .and_then(|sent| sent.get("action"))
            .and_then(|action| action.get("type"))
            .and_then(Value::as_str);
        if let (Some(action), Some(object)) = (action, step.as_object_mut()) {
            object.insert("action".to_string(), Value::String(action.to_string()));
        }
    }
}

/// One line for a batch's steps, numbered from 1 in the order they ran
/// (the daemon's `index` is 0-based and read like a count), each named by
/// its action when [`label_action_steps`] supplied one.
fn step_list(steps: &[Value], with_error: bool) -> String {
    steps
        .iter()
        .enumerate()
        .map(|(position, step)| {
            let kind = text(step, "kind").unwrap_or_default();
            let kind = match text(step, "action") {
                Some(action) if kind == "action" => action,
                _ => kind,
            };
            let mark = match step.get("ok") {
                Some(Value::Bool(false)) if with_error => {
                    format!(" FAILED {}", text(step, "error").unwrap_or_default())
                }
                Some(Value::Bool(false)) => " FAILED".to_string(),
                _ => String::new(),
            };
            format!("#{} {kind}{mark}", position + 1)
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// A successful observed batch (`POST /agent/actions` with `observe`) as text:
/// the verdict and step count, one short line for the steps, then the screen
/// the batch ended on — rendered once, exactly as an observed single action
/// is. `None` keeps the daemon's JSON: a failure (its evidence is the whole
/// body), an unobserved batch, or a body without a screen.
///
/// Measured on i13 (Settings → 蓝牙): the batch text was the raw JSON, about
/// 4.3 KB, with the end screen repeated in `structuredContent`. Compact, the
/// batch costs the model fewer bytes than the single calls it replaces.
pub fn batch(json: &Value) -> Option<String> {
    if json.get("ok") != Some(&Value::Bool(true)) || json.get("error").is_some() {
        return None;
    }
    let screen = observed(json)?;
    let mut lines = screen.lines();
    let mut head = lines.next()?.to_string();
    let steps = json.get("steps").and_then(Value::as_array);
    let total = steps.map_or(0, Vec::len);
    let completed = text(json, "completed").unwrap_or_else(|| total.to_string());
    let applied = text(json, "applied_actions").unwrap_or_else(|| "0".to_string());
    head.push_str(&format!(" · {completed}/{total} steps · {applied} applied"));
    let mut out = vec![head];
    if let Some(steps) = steps {
        out.extend(image_check_lines(json));
        let list = step_list(steps, true);
        if !list.is_empty() {
            out.push(format!("steps: {list}"));
        }
        // Which app a launch by name opened (a loose name can match a longer one).
        for (position, step) in steps.iter().enumerate() {
            let Some(resolved) = step.get("resolved") else {
                continue;
            };
            let index = position + 1;
            out.push(format!(
                "resolved: step #{index} app {:?} → {} ({}, {} match)",
                text(resolved, "app").unwrap_or_default(),
                text(resolved, "name").unwrap_or_default(),
                text(resolved, "bundle_id").unwrap_or_default(),
                text(resolved, "match").unwrap_or_default(),
            ));
        }
    }
    out.extend(lines.map(str::to_string));
    Some(out.join("\n"))
}

/// Bounded JSON text for a field a model may need verbatim (outputs, a
/// diagnosis): whole when small, cut on a char boundary with `…` otherwise.
fn bounded_json(value: &Value, limit: usize) -> String {
    let mut rendered = value.to_string();
    if rendered.len() > limit {
        let cut = (0..=limit).rev().find(|i| rendered.is_char_boundary(*i)).unwrap_or(0);
        rendered.truncate(cut);
        rendered.push('…');
    }
    rendered
}

/// `phone_flow_list`, one row per flow: id, risk, compat verdict, whether it
/// was ever verified on hardware, its inputs, and a one-line description.
/// The full entries (steps metadata, verified_on, app versions) stay in the
/// structured copy and behind `detail=true`.
pub fn flow_list(json: &Value) -> Option<String> {
    let flows = json.get("flows")?.as_array()?;
    let mut out = vec![format!(
        "{} flows (id · risk · compat · inputs — description); phone_flow_run(id) runs one",
        flows.len()
    )];
    for flow in flows {
        let id = text(flow, "id").unwrap_or_default();
        let risk = text(flow, "risk").unwrap_or_default();
        let compat = flow
            .get("compat")
            .and_then(|c| text(c, "compat").or_else(|| c.as_str().map(str::to_string)))
            .unwrap_or_default();
        let verified = if flow.get("verified") == Some(&Value::Bool(true)) { "" } else { " (unverified)" };
        let inputs = flow
            .get("inputs")
            .and_then(Value::as_object)
            .map(|inputs| inputs.keys().cloned().collect::<Vec<_>>().join(","))
            .filter(|s| !s.is_empty())
            .map(|s| format!(" · inputs {s}"))
            .unwrap_or_default();
        let mut description = text(flow, "description").unwrap_or_default();
        if description.chars().count() > 80 {
            description = description.chars().take(79).collect::<String>() + "…";
        }
        out.push(format!("{id} · {risk} · {compat}{verified}{inputs} — {description}"));
    }
    Some(out.join("\n"))
}

/// `phone_flow_run`'s summary, compact: verdict, counts, outputs, the
/// failure's diagnosis when it failed, and the hint. The whole summary (every
/// step result) stays in the structured copy.
pub fn flow_run(summary: &Value) -> Option<String> {
    let result = summary.get("result")?;
    let flow = text(summary, "flow").unwrap_or_default();
    let ok = result.get("ok") == Some(&Value::Bool(true));
    let completed = text(result, "completed").unwrap_or_else(|| "?".to_string());
    let applied = text(result, "applied_actions").unwrap_or_else(|| "?".to_string());
    let mut head = if text(result, "outcome").as_deref() == Some("unknown") {
        // Never a count we do not have: the request left, the answer did not
        // say what the phone did.
        let reason = text(result, "reason").unwrap_or_default();
        format!("UNKNOWN outcome for flow {flow} ({reason}): the phone may have acted")
    } else if ok {
        format!("ok · flow {flow} · {completed} steps completed · {applied} applied")
    } else {
        let error = text(result, "error").unwrap_or_else(|| "failed".to_string());
        let failed = text(result, "failed_step").unwrap_or_default();
        format!("FAILED flow {flow}: {error} · failed step {failed} · {completed} completed · {applied} applied")
    };
    match result.get("retry_safe").and_then(Value::as_bool) {
        Some(false) if !ok => head.push_str(" · retry_safe=false: DO NOT replay"),
        Some(true) if !ok => head.push_str(" · retry_safe"),
        _ => {}
    }
    if let Some(compat) = summary.get("compat").and_then(|c| text(c, "compat")) {
        head.push_str(&format!(" · compat {compat}"));
    }
    let mut out = vec![head];
    if let Some(from) = text(result, "fallback_from") {
        out.push(format!("ran the other-language variant after {from} missed"));
    }
    if let Some(outputs) = summary.get("outputs") {
        out.push(format!("outputs: {}", bounded_json(outputs, 2000)));
    }
    if let Some(verify) = summary.get("verify") {
        out.push(format!("verify: {}", bounded_json(verify, 600)));
    }
    if !ok {
        if let Some(diagnosis) = result.get("diagnosis") {
            out.push(format!("diagnosis: {}", bounded_json(diagnosis, 1500)));
        }
    }
    if let Some(hint) = text(summary, "hint") {
        out.push(format!("hint: {hint}"));
    }
    Some(out.join("\n"))
}

/// A failed batch, compact: the verdict line a caller branches on, the step
/// list with the failure marked, the failed step's own evidence (its large
/// observation and timing left to the structured copy), and the screen the
/// batch ended on when the daemon observed one. `None` when the body is not a
/// failed batch, so the caller keeps the raw JSON.
/// Bounded state-check evidence remains visible when structured output is off
/// or slim; never print values, labels or identifiers from this diagnostic.
pub fn target_state_diagnostics(json: &Value) -> Option<String> {
    let diagnostic = json.get("target_diagnostics")?;
    let candidates = diagnostic.get("candidates")?.as_array()?;
    let mut lines = vec!["target check (current tree indexes; read fresh elements before acting):".to_string()];
    for candidate in candidates.iter().take(12) {
        let Some(index) = candidate.get("index").and_then(Value::as_u64) else { continue; };
        let kind: String = candidate.get("kind").and_then(Value::as_str).unwrap_or("").chars().take(40).collect();
        let rect = candidate.get("rect").and_then(Value::as_array).filter(|rect| rect.len()==4)
            .and_then(|rect| rect.iter().map(Value::as_f64).collect::<Option<Vec<_>>>())
            .filter(|rect| rect.iter().all(|number| number.is_finite()));
        let bounds = rect.map(|rect| format!(" rect=[{:.1},{:.1},{:.1},{:.1}]",rect[0],rect[1],rect[2],rect[3])).unwrap_or_default();
        let checks = candidate.get("unproven").and_then(Value::as_array).map(|checks| checks.iter().take(4).filter_map(|check| {
            let field=check.get("field").and_then(Value::as_str)?;
            if !matches!(field,"value"|"focused"|"enabled"|"visible") {return None;}
            let expected=check.get("expected").and_then(Value::as_bool).map(|value|value.to_string()).unwrap_or_else(||"requested".into());
            let reason: String=check.get("reason").and_then(Value::as_str).unwrap_or("unavailable").chars().take(40).collect();
            Some(format!("{field}={expected}: {reason}"))
        }).collect::<Vec<_>>().join("; ")).unwrap_or_default();
        lines.push(format!("  #{index} [{kind}]{bounds} {}",if checks.is_empty() {"matches"} else {&checks}));
    }
    if let Some(omitted) = diagnostic.get("omitted").and_then(Value::as_u64).filter(|n|*n>0) {
        lines.push(format!("  {omitted} more candidates omitted"));
    }
    Some(lines.join("\n"))
}

fn image_check_lines(json:&Value)->Vec<String> {
    json.get("steps").and_then(Value::as_array).into_iter().flatten()
        .filter(|step|step["kind"]=="assert_image").filter_map(|step| {
            let observation=step.get("observation")?;
            let index=step.get("index").and_then(Value::as_u64).map(|n|n+1).unwrap_or(0);
            let fields=["read","matched","similarity","min_similarity","checked_region","matched_region","reason"]
                .into_iter().filter_map(|key|observation.get(key).map(|value|format!("{key}={value}"))).collect::<Vec<_>>();
            Some(format!("image step {index}: {}",fields.join(" ")))
        }).collect()
}

/// Which steps are done and where to go on, when the failed step itself did
/// nothing. An unknown or partial step gets the warning instead: its effect
/// must be read off the screen, never repeated blindly.
fn rest_of_batch(json: &Value) -> Option<String> {
    if json.get("error").and_then(Value::as_str) == Some("screen_private") {
        return None;
    }
    let step = json.get("failed_step").and_then(Value::as_u64)? + 1;
    let applied = json.get("applied_actions").and_then(Value::as_u64).unwrap_or(0);
    let outcome = text(json, "failed_step_outcome").or_else(|| text(json, "outcome"))?;
    // A `not_sent` step can still carry a receipt of something that reached
    // the phone (a cleared field, a closed app); the receipt wins.
    let count = |key: &str| json.get(key).and_then(Value::as_u64).unwrap_or(0) > 0;
    let acted = json.pointer("/action_evidence/delivery/status").and_then(Value::as_str) == Some("uncertain")
        || text(json, "batch_outcome").as_deref() == Some("unknown")
        || ["characters_uncertain", "swipes_confirmed", "swipes_uncertain", "native_mutations_confirmed", "native_mutations_uncertain"]
            .into_iter().any(count)
        || json.pointer("/detail/clear_applied") == Some(&Value::Bool(true))
        || json.get("replacement").is_some()
        || json.get("app_lifecycle").is_some();
    match if acted { "unknown" } else { outcome.as_str() } {
        "not_sent" | "no_effect" if applied > 0 && step > 1 => Some(format!(
            "steps before #{step} already ran: do not send them again; once the screen is right, send only what is left from step #{step}"
        )),
        "unknown" => Some(format!(
            "step #{step} may have acted: read the screen to see whether it did, and do not send it again automatically"
        )),
        _ => None,
    }
}

pub fn failed_batch(json: &Value) -> Option<String> {
    if json.get("ok") != Some(&Value::Bool(false)) {
        return None;
    }
    let steps = json.get("steps").and_then(Value::as_array)?;
    let error = text(json, "error").unwrap_or_else(|| "failed".to_string());
    // `failed_step` is the daemon's 0-based index; the text numbers steps from 1.
    let failed = json
        .get("failed_step")
        .and_then(Value::as_u64)
        .map(|index| (index + 1).to_string())
        .or_else(|| text(json, "failed_step"));
    let completed = text(json, "completed").unwrap_or_default();
    let applied = text(json, "applied_actions").unwrap_or_else(|| "0".to_string());
    let outcome = text(json, "batch_outcome")
        .or_else(|| text(json, "outcome"))
        .unwrap_or_default();
    let retry_safe = json.get("retry_safe").and_then(Value::as_bool);
    let total = steps.len().max(
        json.get("requested_steps")
            .and_then(Value::as_u64)
            .map_or(0, |n| n as usize),
    );
    // Privacy redaction deliberately withholds the failing step: do not
    // invent an index or render an empty "step  of N".
    let position = failed.map(|index| format!("step {index} of {total}"))
        .unwrap_or_else(|| format!("step unavailable of {total}"));
    let mut head = format!(
        "FAILED {error} · {position} · {completed} completed · {applied} applied · {outcome}"
    );
    match retry_safe {
        Some(true) => head.push_str(" · retry_safe"),
        Some(false) => head.push_str(" · retry_safe=false: DO NOT replay; read the screen first"),
        None => {}
    }
    let mut out = vec![head];
    // A partly typed text has its own line below, with the exact next call.
    if json.get("characters_confirmed").is_none() {
        if let Some(hint) = json.get("hint").and_then(Value::as_str) {
            out.push(format!("next: {}", hint.chars().take(320).collect::<String>()));
        }
    }
    out.extend(rest_of_batch(json));
    receipt_lines(json, &mut out);
    if let Some(receipt) = json.get("app_lifecycle") {
        let facts = ["terminate_acknowledged", "launch_attempted"].into_iter()
            .filter_map(|key| receipt.get(key).and_then(Value::as_bool)
                .map(|value| format!("{key}={value}")))
            .collect::<Vec<_>>();
        if !facts.is_empty() { out.push(format!("app lifecycle: {}", facts.join(" · "))); }
    }

    if let Some(diagnostics) = target_state_diagnostics(json) { out.push(diagnostics); }

    // A long text that stopped part-way: how far it got is the whole point.
    // `remaining_text` itself stays in the structured content.
    if let Some(confirmed) = json.get("characters_confirmed").and_then(Value::as_u64) {
        let total = json
            .get("characters_total")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let uncertain = json
            .get("characters_uncertain")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let token = json.get("continue_token").and_then(Value::as_str).filter(|token|
            json.get("continuation_safe").and_then(Value::as_bool) == Some(true)
            && json.get("characters_uncertain").and_then(Value::as_u64) == Some(0)
            && token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        let next = if let Some(token) = token {
            format!("continue only with phone_type {{\"continue_token\":\"{token}\"}}; omit text, clear and budget_ms")
        } else {
            "inspect the original field and its input context before explicitly typing only what is missing with clear=false; never resend the whole text".to_string()
        };
        out.push(format!("text: {confirmed} of {total} characters typed, {uncertain} uncertain; {next}"));
    }
    out.extend(image_check_lines(json));
    let list = step_list(steps, false);
    if !list.is_empty() {
        out.push(format!("steps: {list}"));
    }
    // The failed step's evidence, minus the bulk a model does not need to
    // decide the next move (its full tree and timing stay structured).
    let failed_step = steps
        .iter()
        .find(|step| step.get("ok") == Some(&Value::Bool(false)))
        .or_else(|| steps.last());
    if let Some(Value::Object(step)) = failed_step {
        let mut detail = serde_json::Map::new();
        for (key, value) in step {
            if matches!(
                key.as_str(),
                "observation" | "timing" | "elements" | "delta" | "screen" | "ax_stats"
            ) {
                continue;
            }
            detail.insert(key.clone(), value.clone());
        }
        let mut rendered = Value::Object(detail).to_string();
        if rendered.len() > 1200 {
            let cut = (0..=1200).rev().find(|i| rendered.is_char_boundary(*i)).unwrap_or(0);
            rendered.truncate(cut);
            rendered.push('…');
        }
        out.push(format!("failed step: {rendered}"));
    }
    // The end screen, when the daemon observed one, rendered like a success.
    let end = json
        .get("observation")
        .or_else(|| failed_step.and_then(|step| step.get("observation")));
    if let Some(Value::Object(observation)) = end {
        let mut view = observation.clone();
        view.insert("ok".to_string(), Value::Bool(true));
        if let Some(screen) = observed(&Value::Object(view)) {
            let mut lines = screen.lines();
            if let Some(first) = lines.next() {
                out.push(format!("end screen: {}", first.trim_start_matches("ok · ")));
            }
            out.extend(lines.map(str::to_string));
        } else if observation.get("read") == Some(&Value::Bool(false)) {
            let hint = text(&Value::Object(observation.clone()), "hint").unwrap_or_default();
            out.push(format!("end screen: unreadable — {hint}"));
        }
    }
    Some(out.join("\n"))
}

fn list_app_changed(json: &Value) -> Option<String> {
    if text(json, "error").as_deref() != Some("app_changed") {
        return None;
    }
    let detail = match (text(json, "expected_app"), text(json, "app")) {
        (Some(expected), Some(app)) => format!("expected {expected}, now {app}. No"),
        (None, Some(app)) => format!("now {app}. No"),
        (Some(expected), None) => format!("expected {expected}. No"),
        (None, None) => "no".to_string(),
    };
    Some(format!("App changed: {detail} swipe was sent. Read the screen again and confirm the target app is in front."))
}

fn list_delivery_warning(json: &Value) -> Option<String> {
    let uncertain = json
        .get("swipes_uncertain")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    (uncertain>0).then(|| format!("delivery: {} confirmed swipes, {uncertain} uncertain; do not automatically repeat this call",
        json.get("swipes_confirmed").and_then(Value::as_u64).unwrap_or(0)))
}


/// `phone_collect_list`: the verdict, then one line per collected row.
pub fn collected_list(json: &Value) -> Option<String> {
    if let Some(refusal) = list_app_changed(json) {
        return Some(refusal);
    }
    let rows = json.get("rows")?.as_array()?;
    let mut out = vec![format!(
        "collected {} rows over {} pages ({} swipes); stop_reason={} complete={}",
        rows.len(),
        json.get("pages").and_then(Value::as_array).map_or(0, Vec::len),
        text(json, "swipes").unwrap_or_else(|| "0".to_string()),
        text(json, "stop_reason").unwrap_or_else(|| "?".to_string()),
        text(json, "complete").unwrap_or_else(|| "false".to_string()),
    )];
    if let Some(warning) = list_delivery_warning(json) {
        out.push(warning);
    }
    if let Some(app) = text(json, "app") {
        out[0].push_str(&format!(" in {app}"));
    }
    if let Some(coverage) = text(json, "coverage") {
        out.push(format!("coverage: {coverage}"));
    }
    if let Some(error) = text(json, "stop_error") {
        out.push(format!("stopped by: {}", clip(&error)));
    }
    if let Some(count) = text(json, "rows_with_children") {
        out.push(format!(
            "{count} rows have child text their own label lacks (after \"+\"); the order of fields inside a label can differ between rows"
        ));
    }
    for row in rows {
        let mut line = format!(
            "p{} {} \"{}\"",
            text(row, "page").unwrap_or_default(),
            text(row, "kind").unwrap_or_default(),
            clip(&text(row, "label").unwrap_or_default())
        );
        if let Some(value) = text(row, "value") {
            line.push_str(&format!(" value=\"{}\"", clip(&value)));
        }
        if let Some(identifier) = text(row, "identifier") {
            line.push_str(&format!(" id={identifier}"));
        }
        for child in row.get("children").and_then(Value::as_array).into_iter().flatten() {
            line.push_str(&format!(" + {}", text(child, "kind").unwrap_or_default()));
            if let Some(label) = text(child, "label").filter(|label| !label.is_empty()) {
                line.push_str(&format!(" \"{}\"", clip(&label)));
            }
            if let Some(value) = text(child, "value") {
                line.push_str(&format!(" value=\"{}\"", clip(&value)));
            }
        }
        if let Some(omitted) = text(row, "children_omitted") {
            line.push_str(&format!(" + {omitted} more"));
        }
        out.push(line);
    }
    if let Some(snapshot) = text(json, "snapshot") {
        out.push(format!("snapshot (last page): {snapshot}"));
    }
    Some(out.join("\n"))
}

fn found_row(row: &Value) -> String {
    let rect = row
        .get("rect")
        .and_then(Value::as_array)
        .map(|r| r.iter().map(|v| v.as_f64().map_or("?".to_string(), |v| format!("{v:.0}"))).collect::<Vec<_>>().join(","))
        .unwrap_or_default();
    let mut line = format!(
        "[{}] {} \"{}\" @{rect}",
        text(row, "index").unwrap_or_else(|| "?".to_string()),
        text(row, "kind").unwrap_or_default(),
        clip(&text(row, "label").unwrap_or_default()),
    );
    if let Some(value) = text(row, "value") {
        line.push_str(&format!(" value=\"{}\"", clip(&value)));
    }
    line
}

/// `phone_scroll_find`: found or why not, with the target or candidates.
pub fn found_label(json: &Value) -> Option<String> {
    if let Some(refusal) = list_app_changed(json) {
        return Some(refusal);
    }
    let found = json.get("found")?.as_bool()?;
    let mut out = vec![format!(
        "found={found} stop_reason={} swipes={}{}",
        text(json, "stop_reason").unwrap_or_else(|| "?".to_string()),
        text(json, "swipes").unwrap_or_else(|| "0".to_string()),
        text(json, "error").map_or(String::new(), |e| format!(" error={e}")),
    )];
    if let Some(warning) = list_delivery_warning(json) {
        out.push(warning);
    }
    if let Some(app) = text(json, "app") {
        out[0].push_str(&format!(" in {app}"));
    }
    if let Some(target) = json.get("target").filter(|t| t.is_object()) {
        out.push(format!("target: {}", found_row(target)));
    }
    if let Some(cover) = json.get("covered_by").filter(|c| c.is_object()) {
        out.push(format!(
            "covered by: {} \"{}\"",
            text(cover, "kind").unwrap_or_default(),
            clip(&text(cover, "label").unwrap_or_default())
        ));
    }
    if let Some(candidates) = json.get("candidates").and_then(Value::as_array).filter(|c| !c.is_empty()) {
        out.push("candidates:".to_string());
        out.extend(candidates.iter().map(|row| format!("  {}", found_row(row))));
    }
    if let Some(seen) = json.get("seen_earlier").and_then(Value::as_array).filter(|s| !s.is_empty()) {
        out.push("seen earlier, scrolled off:".to_string());
        out.extend(seen.iter().map(|row| {
            format!(
                "  page {} {} \"{}\"",
                text(row, "page").unwrap_or_else(|| "?".to_string()),
                text(row, "kind").unwrap_or_default(),
                clip(&text(row, "label").unwrap_or_default())
            )
        }));
    }
    if let Some(hint) = text(json, "hint") {
        out.push(format!("hint: {hint}"));
    }
    if let Some(snapshot) = text(json, "snapshot") {
        out.push(format!("snapshot: {snapshot}"));
    }
    Some(out.join("\n"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn duplicate_targets_use_actual_viewport_and_preserve_snapshot_identity() {
        let mut body = serde_json::json!({"ok":true,"snapshot":"original","screen":{"width":400,"height":800},
            "elements":[{"index":7,"kind":"Button","label":"Close","rect":[20,40,40,80]},
                {"index":12,"kind":"Button","label":"Close","rect":[320,640,40,80]},
                {"index":19,"kind":"Button","label":"Next","rect":[1,2,3,4]}]});
        add_normalized_bounds(&mut body);
        assert_eq!(body["snapshot"], "original");
        assert_eq!(body["elements"][0]["index"], 7);
        assert_eq!(body["elements"][1]["rect"], serde_json::json!([320,640,40,80]));
        assert_eq!(body["elements"][0]["normalized_bounds"], serde_json::json!([0.05,0.05,0.1,0.1]));
        assert!(body["elements"][2].get("normalized_bounds").is_none());
        let text = elements(&body).unwrap();
        assert!(text.contains("bounds=[0.0500,0.0500,0.1000,0.1000]"), "{text}");
        assert!(text.contains("bounds=[0.8000,0.8000,0.1000,0.1000]"), "{text}");
        body["screen"]["width"] = 0.into();
        add_normalized_bounds(&mut body);
        assert!(body["elements"][0].get("normalized_bounds").is_none());
        assert!(!elements(&body).unwrap().contains("bounds="));
    }

    #[test]
    fn redacted_batch_failure_does_not_render_a_blank_step_number() {
        let result = super::failed_batch(&serde_json::json!({
            "ok": false, "error": "screen_private", "requested_steps": 2,
            "steps": [], "retry_safe": true, "outcome": "not_sent"
        })).unwrap();
        assert!(result.contains("step unavailable of 2"), "{result}");
        assert!(!result.contains("step  of"), "{result}");
    }

    #[test]
    fn list_summaries_keep_uncertain_swipe_warning() {
        let report=serde_json::json!({"ok":false,"found":false,"rows":[],"pages":[],
            "swipes":0,"swipes_confirmed":0,"swipes_uncertain":1,"stop_reason":"swipe_failed","complete":false});
        for text in [super::collected_list(&report).unwrap(),super::found_label(&report).unwrap()] {
            assert!(text.contains("1 uncertain"));
            assert!(text.contains("do not automatically repeat"));
        }
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn no_scroll_progress_observed_advice() {
        let mut body = json!({"ok":true,"snapshot":"S1","delta":{}});
        assert!(!observed(&body).unwrap().contains("NO SCROLL PROGRESS"));
        body["no_scroll_progress"] = true.into();
        let text = observed(&body).unwrap();
        assert!(text
            .lines()
            .next()
            .unwrap()
            .contains(" · NO SCROLL PROGRESS"));
        assert!(text.contains("No element in the accessibility tree moved, appeared or disappeared;"));
        assert!(!text.contains("only values changed"));
        assert!(text.contains("Check a screenshot before deciding; do not keep scrolling blindly."));
        assert!(text.contains("This does not mean the list has been fully read."));
    }

    #[test]
    fn collect_app_changed_text_names_app_and_refusal() {
        for (apps, expected) in [
            (json!({"app":"Settings"}), "App changed: now Settings. No swipe was sent. Read the screen again and confirm the target app is in front."),
            (json!({"expected_app":"Music","app":"时钟"}), "App changed: expected Music, now 时钟. No swipe was sent. Read the screen again and confirm the target app is in front."),
            (json!({"expected_app":"Music"}), "App changed: expected Music. No swipe was sent. Read the screen again and confirm the target app is in front."),
            (json!({}), "App changed: no swipe was sent. Read the screen again and confirm the target app is in front."),
        ] {
            let mut refused = json!({"ok":false,"error":"app_changed","swipes":0});
            refused.as_object_mut().unwrap().extend(apps.as_object().unwrap().clone());
            for render in [collected_list, found_label] {
                assert_eq!(render(&refused).unwrap(), expected);
            }
        }
        assert!(collected_list(&json!({"rows":[],"app":"Music"}))
            .unwrap()
            .contains("in Music"));
        assert!(found_label(&json!({"found":true,"app":"Music"}))
            .unwrap()
            .contains("in Music"));
    }

    #[test]
    fn a_collected_list_prints_its_verdict_and_one_line_per_row() {
        let body = json!({
            "ok": true, "rows": [
                {"kind": "Cell", "label": "A · 12:00", "page": 1},
                {"kind": "Cell", "label": "B", "value": "3", "page": 2}
            ],
            "pages": [{"page": 1}, {"page": 2}], "swipes": 1,
            "stop_reason": "duplicate_page", "complete": false,
            "coverage": "NOT proven complete", "snapshot": "S1"
        });
        let text = collected_list(&body).unwrap();
        assert!(text.starts_with("collected 2 rows over 2 pages (1 swipes); stop_reason=duplicate_page complete=false"), "{text}");
        assert!(text.contains("p2 Cell \"B\" value=\"3\""), "{text}");
        assert!(text.contains("coverage: NOT proven complete"));
        assert!(text.ends_with("snapshot (last page): S1"));
    }

    #[test]
    fn a_collected_row_prints_the_child_text_its_label_lacks() {
        let body = json!({
            "ok": true, "rows": [
                {"kind": "Cell", "label": "2026.01.10, - ¥ 1,000", "identifier": "cell_transaction", "page": 1,
                 "children": [{"kind": "Button", "label": "示例商店"}, {"kind": "Switch", "label": "", "value": "1"}],
                 "children_omitted": 2},
                {"kind": "Cell", "label": "B", "page": 1}
            ],
            "rows_with_children": 1, "pages": [{"page": 1}], "swipes": 0,
            "stop_reason": "max_pages", "complete": false
        });
        let text = collected_list(&body).unwrap();
        assert!(text.contains("p1 Cell \"2026.01.10, - ¥ 1,000\" id=cell_transaction + Button \"示例商店\" + Switch value=\"1\" + 2 more"), "{text}");
        assert!(text.contains("1 rows have child text"), "{text}");
        assert!(text.lines().any(|line| line == "p1 Cell \"B\""), "{text}");
    }

    #[test]
    fn a_find_verdict_keeps_its_candidates() {
        let body = json!({
            "ok": false, "found": false, "stop_reason": "ambiguous", "swipes": 0,
            "error": "ambiguous_element_label", "snapshot": "S2",
            "candidates": [{"index": 3, "kind": "StaticText", "rect": [16.0, 100.0, 300.0, 40.0]}]
        });
        let text = found_label(&body).unwrap();
        assert!(text.starts_with("found=false stop_reason=ambiguous swipes=0 error=ambiguous_element_label"), "{text}");
        assert!(text.contains("  [3] StaticText \"\" @16,100,300,40"), "{text}");
    }

    #[test]
    fn a_find_miss_names_near_misses_a_swipe_carried_off() {
        let body = json!({
            "ok": false, "found": false, "stop_reason": "not_found", "swipes": 2,
            "error": "element_not_found", "candidates": [],
            "seen_earlier": [{"kind": "Button", "label": "截图整理相簿，9个资源。", "page": 2}]
        });
        let text = found_label(&body).unwrap();
        assert!(text.contains("seen earlier, scrolled off:\n  page 2 Button \"截图整理相簿，9个资源。\""), "{text}");
    }

    #[test]
    fn failed_dispatch_keeps_read_advice_and_no_replay_verdict() {
        let summary = failed_batch(&serde_json::json!({
            "ok": false, "steps": [], "error": "runner_pre_dispatch_failed",
            "hint": "read_failing: wait for drivable=true", "retry_safe": false,
            "applied_actions": 1, "failed_step": 1, "batch_outcome": "partially_applied"
        })).unwrap();
        assert!(summary.contains("read_failing"));
        assert!(summary.contains("DO NOT replay"));
    }

    #[test]
    fn a_failed_batch_keeps_the_verdict_and_the_failed_step_but_not_the_bulk() {
        let body = json!({
            "ok": false,
            "error": "wait_for_timeout",
            "failed_step": 1,
            "completed": 1,
            "applied_actions": 1,
            "outcome": "not_sent",
            "batch_outcome": "applied_partially",
            "retry_safe": false,
            "steps": [
                {"index": 0, "kind": "action", "action": "tap_label", "ok": true, "timing": {"total_ms": 900}},
                {"index": 1, "kind": "wait_for", "ok": false, "error": "wait_for_timeout",
                 "hint": "关于本机 never appeared", "timing": {"total_ms": 8000},
                 "observation": {"snapshot": "S9", "elements": [{"kind": "Button", "label": "x"}]}}
            ],
            "observation": {"snapshot": "S9", "settle": {"reason": "stable", "waited_ms": 600},
                            "elements": [{"kind": "Application", "label": "设置", "rect": [0,0,390,844], "depth": 0},
                                         {"kind": "Button", "label": "通用", "rect": [16,300,358,44], "depth": 2}]}
        });
        let text = failed_batch(&body).unwrap();
        assert!(text.starts_with("FAILED wait_for_timeout · step 2 of 2 · 1 completed · 1 applied · applied_partially · retry_safe=false"), "{text}");
        assert!(text.contains("steps: #1 tap_label · #2 wait_for FAILED"), "{text}");
        assert!(text.contains("\"hint\":\"关于本机 never appeared\""), "{text}");
        assert!(!text.contains("total_ms"), "timing stays structured: {text}");
        assert!(text.contains("end screen: snapshot S9"), "{text}");
        assert!(text.len() < body.to_string().len(), "{text}");
        // A success is not a failed batch.
        assert!(failed_batch(&json!({"ok": true, "steps": []})).is_none());
    }

    #[test]
    fn a_tree_reads_as_one_line_per_row_with_hidden_rows_summarized() {
        let body = json!({
            "snapshot": "S1",
            "elements": [
                {"kind": "Application", "label": "设置", "rect": [0, 0, 440, 956], "depth": 0},
                {"kind": "Button", "label": "通用", "identifier": "com.apple.settings.general", "rect": [20, 700, 400, 50], "depth": 3},
                {"kind": "Switch", "label": "飞行模式", "value": "0", "rect": [20, 300, 400, 50], "depth": 3},
                {"kind": "Cell", "label": "隐私", "visible": false, "rect": [20, 1300, 400, 50], "depth": 3}
            ],
            "alert": null,
            "timing": {"total_ms": 900}
        });
        let text = elements(&body).unwrap();
        assert_eq!(
            text,
            "snapshot S1 · 4 rows (tap: element=#N + snapshot)\n\
             #0 [Application] \"设置\"\n\
             #1 [Button] \"通用\"\n\
             #2 [Switch] \"飞行模式\" value=0\n\
             (1 rows off-screen or not drawn: \"隐私\")"
        );
    }

    #[test]
    fn hidden_rows_expand_with_original_indexes_and_state_only_on_request() {
        let body = json!({"snapshot":"S", "elements":[
            {"index":3,"kind":"Button","label":"Visible"},
            {"index":17,"kind":"Button","label":"Hidden","identifier":"hidden-id","value":"42","visible":false},
            {"index":21,"kind":"StaticText","label":"Visible","visible":false},
            {"index":25,"kind":"Cell","label":"","visible":false}
        ]});
        let compact = elements(&body).unwrap();
        assert!(compact.contains("3 rows off-screen or not drawn"), "{compact}");
        assert!(!compact.contains("#17"), "{compact}");
        let expanded = elements_with_hidden(&body, true).unwrap();
        for expected in [
            "#3 [Button] \"Visible\"",
            "#17 [Button] \"Hidden\" id=hidden-id value=42 hidden",
            "#21 [StaticText] \"Visible\" hidden",
            "#25 [Cell] \"\" hidden",
            "scroll into view before acting",
        ] {
            assert!(expanded.contains(expected), "{expanded}");
        }
        assert!(!expanded.contains("rows off-screen or not drawn:"), "{expanded}");
        assert_eq!(body["elements"][1]["visible"], false);
    }

    #[test]
    fn hidden_rows_keep_full_generated_identifiers_and_escape_line_breaks() {
        let uuid = "12345678-1234-1234-1234-123456789012";
        let long = "identifier-".repeat(20);
        let body = json!({"snapshot":"S", "elements":[
            {"index":10,"kind":"Button","label":"A\nB","identifier":uuid,"value":"one\r\ntwo","visible":false},
            {"index":15,"kind":"Button","label":"Long","identifier":long,"visible":false},
            {"index":18,"kind":"Cell","label":"Same","identifier":"Same","visible":false},
            {"index":19,"kind":"TextField","label":"","placeholder":"first\nsecond","identifier":"id\r\nnext","visible":false}
        ]});
        let expanded = elements_with_hidden(&body, true).unwrap();
        let lines: Vec<_> = expanded.lines().filter(|line| line.starts_with('#')).collect();
        assert_eq!(lines.len(), 4, "{expanded}");
        assert!(lines[0].contains("A\\nB") && lines[0].contains("value=one\\r\\ntwo"), "{expanded}");
        assert!(lines[0].contains(uuid), "{expanded}");
        assert!(lines[1].contains(&long), "{expanded}");
        assert!(lines[2].contains("id=Same"), "{expanded}");
        assert!(lines[3].contains("id=id\\r\\nnext") && lines[3].contains("placeholder=first\\nsecond"), "{expanded}");
        assert!(lines.iter().all(|line| line.ends_with(" hidden")), "{expanded}");
        // One header and one hidden-state notice plus exactly four row lines.
        assert_eq!(expanded.lines().count(), 6, "{expanded}");
        // The serialized source remains untouched for programmatic consumers.
        assert_eq!(body["elements"][0]["value"], "one\r\ntwo");
    }

    #[test]
    fn expanded_hidden_rows_still_obey_text_budgets() {
        for count in [201, 1000] {
            let rows: Vec<Value> = (0..count).map(|i| json!({
                "index":i + 10,"kind":"Button","label":format!("Hidden {i}"),"visible":false
            })).collect();
            let body = json!({"snapshot":"S","elements":rows});
            let expanded = elements_with_hidden(&body, true).unwrap();
            assert_eq!(expanded.lines().filter(|line| line.starts_with('#')).count(), SCREEN_ROW_LIMIT);
            assert!(expanded.contains(&format!("{} rows omitted by text budget", count - SCREEN_ROW_LIMIT)), "{expanded}");
            assert!(expanded.contains("partial view, not evidence of absence"));
        }
        let rows: Vec<Value> = (0..200).map(|i| json!({
            "index":i,"kind":"Button","label":"界".repeat(80),
            "identifier":format!("{i}{}", "号".repeat(79)),"visible":false
        })).collect();
        let expanded = elements_with_hidden(&json!({"snapshot":"S","elements":rows}), true).unwrap();
        let lines: Vec<_> = expanded.lines().filter(|line| line.starts_with('#')).collect();
        assert!(lines.len() < SCREEN_ROW_LIMIT);
        assert!(lines.iter().map(|line| line.len() + 1).sum::<usize>() <= SCREEN_ROW_BYTES);
        assert!(expanded.contains("rows omitted by text budget"));
    }

    #[test]
    fn decoration_is_left_out_but_indexes_stay() {
        let body = json!({
            "snapshot": "S",
            "elements": [
                {"kind": "Cell", "label": "", "depth": 4},
                {"kind": "Button", "label": "通用", "identifier": "com.apple.settings.general", "depth": 5},
                {"kind": "StaticText", "label": "通用", "depth": 6},
                {"kind": "Image", "label": "chevron.forward", "depth": 6},
                {"kind": "Button", "label": "建议", "identifier": "a.b.940554BD-3D6C-4A59-B3ED-B00900978BB8", "depth": 5},
                {"kind": "StaticText", "label": "2", "depth": 6}
            ]
        });
        assert_eq!(
            elements(&body).unwrap(),
            "snapshot S · 6 rows (tap: element=#N + snapshot)\n\
             #1 [Button] \"通用\"\n\
             #4 [Button] \"建议\"\n\
             #5 [StaticText] \"2\"\n\
             (3 decorative/layout rows omitted)"
        );
    }

    #[test]
    fn an_error_answer_keeps_its_json() {
        assert_eq!(
            elements(&json!({"elements": [], "error": "runner_source_failed"})),
            None
        );
    }

    #[test]
    fn filtered_views_keep_full_snapshot_indexes_and_coverage() {
        let body = json!({"snapshot":"S", "elements":[
            {"index":7,"kind":"Cell","label":"","depth":2},
            {"index":19,"kind":"Button","label":"目标","depth":3}
        ], "scope":{"name":"interactive","rows":2,"of":40},
           "filter":{"matched":5,"returned":2,"omitted":3,"of":9}});
        let before = body.clone();
        for render in [elements(&body).unwrap(), observed(&{
            let mut observed = body.clone();
            observed["ok"] = json!(true);
            observed
        }).unwrap()] {
            assert!(render.contains("#7 [Cell]"), "{render}");
            assert!(render.contains("#19 [Button]"), "{render}");
            assert!(!render.contains("#0 ["), "{render}");
            assert!(render.contains("\"omitted\":3"), "{render}");
            assert!(render.contains("scope:"), "{render}");
            assert!(render.contains("missing rows do not prove absence"));
        }
        assert_eq!(body, before);
    }

    #[test]
    fn screen_budget_bounds_full_and_delta_rows_but_keeps_alerts() {
        let rows: Vec<Value> = (0..240).map(|i| json!({
            "index": i + 1000, "kind":"Button", "label":format!("目标 {i}")
        })).collect();
        let body = json!({"snapshot":"S", "elements":rows,
            "alert":{"text":"Confirm?","buttons":["Cancel"]}});
        let before = body.clone();
        let full = elements(&body).unwrap();
        let mut fallback = body.clone();
        fallback["ok"] = json!(true);
        let delta = json!({"ok":true,"snapshot":"S", "alert":body["alert"],
            "delta":{"added":rows.iter().map(|row| json!({
                "index":row["index"],"element":row
            })).collect::<Vec<_>>(),"removed":[12],"unchanged":3}});
        for text in [full, observed(&fallback).unwrap(), observed(&delta).unwrap()] {
            let lines: Vec<_> = text.lines().filter(|line| line.starts_with('#') || line.starts_with("+ #")).collect();
            assert_eq!(lines.len(), SCREEN_ROW_LIMIT);
            assert!(text.contains("#1000 [Button]"));
            assert!(text.contains("40 rows omitted by text budget"), "{text}");
            assert!(text.contains("not evidence of absence or list completion"));
            assert!(text.contains("alert: \"Confirm?\" buttons: Cancel"));
        }
        assert_eq!(body, before);
    }

    #[test]
    fn screen_byte_budget_handles_unicode_and_long_placeholders() {
        let rows: Vec<Value> = (0..240).map(|i| json!({
            "kind":"TextField", "label":format!("{i}{}", "界".repeat(80)),
            "placeholder":"字".repeat(10_000)
        })).collect();
        let text = elements(&json!({"snapshot":"S","elements":rows})).unwrap();
        let row_bytes: usize = text.lines().filter(|line| line.starts_with('#')).map(|line| line.len()+1).sum();
        assert!(row_bytes <= SCREEN_ROW_BYTES);
        assert!(text.contains("rows omitted by text budget"));
        assert!(text.len() < SCREEN_ROW_BYTES + 1000);
    }

    #[test]
    fn an_observed_action_reads_as_its_change() {
        let body = json!({
            "ok": true,
            "snapshot": "S2",
            "baseline": "S1",
            "settle": {"reason": "stable", "waited_ms": 420, "captures": 1},
            "delta": {
                "added": [{"index": 5, "element": {"kind": "Cell", "label": "关于本机"}}],
                "changed": [{"index": 2, "element": {"kind": "Switch", "label": "飞行模式", "value": "1"}}],
                "removed": [7, 8],
                "unchanged": 12
            }
        });
        assert_eq!(
            observed(&body).unwrap(),
            "ok · snapshot S2 · settle stable 420ms\n\
             ~ #2 [Switch] \"飞行模式\" value=1\n\
             + #5 [Cell] \"关于本机\"\n\
             - 2 removed · = 12 unchanged"
        );
    }

    #[test]
    fn a_change_without_a_new_control_lists_the_ones_still_there() {
        let body = json!({
            "ok": true, "snapshot": "S3",
            "delta": {"added": [], "changed": [], "removed": [0, 1], "unchanged": 30,
                "remaining_controls": [{"index": 4, "element": {"kind": "Button", "label": "继续"}}],
                "remaining_controls_omitted": 3}
        });
        assert_eq!(
            observed(&body).unwrap(),
            "ok · snapshot S3\n- 2 removed · = 30 unchanged\nno new control; still on screen:\n\
             = #4 [Button] \"继续\"\n(3 more controls; phone_elements lists them)"
        );
    }

    #[test]
    fn a_failed_batch_says_where_to_go_on_and_never_to_repeat_an_unknown_step() {
        let mut body = json!({
            "ok": false, "error": "element_not_found", "failed_step": 2, "completed": 2,
            "applied_actions": 2, "outcome": "not_sent", "failed_step_outcome": "not_sent",
            "batch_outcome": "partially_applied", "retry_safe": false, "steps": [],
            "hint": "that control is not on the current screen"
        });
        let text = failed_batch(&body).unwrap();
        assert!(text.contains("next: that control is not on the current screen"), "{text}");
        assert!(text.contains("send only what is left from step #3"), "{text}");
        for (key, receipt) in [
            ("app_lifecycle", json!({"terminate_acknowledged": true})),
            ("native_mutations_uncertain", json!(1)),
            ("action_evidence", json!({"delivery": {"status": "uncertain"}})),
        ] {
            let mut contradicted = body.clone();
            contradicted[key] = receipt;
            let text = failed_batch(&contradicted).unwrap();
            assert!(text.contains("step #3 may have acted") && !text.contains("send only"), "{text}");
        }
        body["error"] = json!("outcome_unknown");
        body["failed_step_outcome"] = json!("unknown");
        body.as_object_mut().unwrap().remove("hint");
        let text = failed_batch(&body).unwrap();
        assert!(text.contains("step #3 may have acted"), "{text}");
        assert!(!text.contains("send only what is left"), "{text}");
        body["error"] = json!("screen_private");
        body["failed_step_outcome"] = json!("not_sent");
        assert!(!failed_batch(&body).unwrap().contains("send only"));
    }

    #[test]
    fn a_bare_ok_is_not_rewritten() {
        assert_eq!(observed(&json!({"ok": true, "transport": "runner"})), None);
    }

    /// The shape `POST /agent/actions` answers on i13 for Settings → 蓝牙.
    fn bluetooth_batch() -> Value {
        json!({
            "ok": true,
            "completed": 2,
            "applied_actions": 1,
            "snapshot": "S9",
            "settle": {"reason": "stable", "waited_ms": 812, "captures": 2},
            "timing": {"total_ms": 1900, "runner_ms": 1500, "runner": [{"call": "GET /source", "count": 2, "ms": 400}]},
            "steps": [
                {"index": 0, "kind": "action", "action": "tap_label", "ok": true},
                {"index": 1, "kind": "wait_for", "ok": true, "attempts": 1, "probe_misses": 1,
                 "observation": {"present": [{"label": "蓝牙", "kind": "Switch", "matched": 1}]}}
            ],
            "elements": [
                {"kind": "Application", "label": "设置", "rect": [0, 0, 390, 844], "depth": 0},
                {"kind": "NavigationBar", "label": "蓝牙", "identifier": "_TtGC7SwiftUI32NavigationStackHosting", "rect": [0, 47, 390, 96], "depth": 11},
                {"kind": "Button", "label": "设置", "rect": [16, 55, 44, 44], "depth": 12},
                {"kind": "Switch", "label": "蓝牙", "value": "1", "rect": [16, 200, 358, 52], "depth": 14},
                {"kind": "StaticText", "label": "AirDrop、隔空播放、查找和定位服务使用蓝牙。", "rect": [32, 260, 326, 40], "depth": 14}
            ],
            "flow_suggestion": {"steps": 2, "hint": "keep this as a flow?"}
        })
    }

    #[test]
    fn an_observed_batch_reads_as_its_verdict_and_end_screen() {
        let body = bluetooth_batch();
        let text = batch(&body).unwrap();
        let first = text.lines().next().unwrap();
        assert!(
            first.starts_with("ok · snapshot S9 · settle stable 812ms"),
            "{text}"
        );
        assert!(first.ends_with("· 2/2 steps · 1 applied"), "{text}");
        assert!(text.contains("steps: #1 tap_label · #2 wait_for"), "{text}");
        assert!(text.contains("[Switch] \"蓝牙\" value=1"), "{text}");
        // What the agent decides from next is kept.
        assert!(text.contains("flow_suggestion:"), "{text}");
        // Diagnostics the model does not need stay in the structured copy.
        assert!(!text.contains("total_ms"), "{text}");
        assert!(!text.contains("probe_misses"), "{text}");
        let json_bytes = body.to_string().len();
        assert!(
            text.len() * 2 < json_bytes,
            "compact {} B vs JSON {json_bytes} B:\n{text}",
            text.len()
        );
    }

    #[test]
    fn a_batch_says_which_app_a_loose_launch_name_opened() {
        let mut body = bluetooth_batch();
        body["steps"][0] = json!({"index": 0, "kind": "action", "ok": true, "resolved": {
            "app": "idol ludo", "name": "Idol Ludo Board",
            "bundle_id": "com.kr.idolludobroard", "match": "partial"}});
        let text = batch(&body).unwrap();
        assert!(
            text.contains(
                "resolved: step #1 app \"idol ludo\" → Idol Ludo Board (com.kr.idolludobroard, partial match)"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_refusal_before_the_first_step_counts_the_requested_steps() {
        // What the daemon answered on hardware for a lone `type` with no
        // focused field: no step results at all.
        let request = json!({"steps": [{"kind": "action", "action": {"type": "text", "text": "zq"}}]});
        let mut body = json!({
            "ok": false, "error": "no_focused_field", "failed_step": 0, "completed": 0,
            "applied_actions": 0, "outcome": "not_sent", "batch_outcome": "nothing_applied",
            "retry_safe": true, "steps": []
        });
        label_action_steps(&mut body, &request);
        let text = failed_batch(&body).unwrap();
        assert!(text.starts_with("FAILED no_focused_field · step 1 of 1 · 0 completed"), "{text}");
    }

    #[test]
    fn a_launch_then_pause_names_the_launch_and_numbers_from_one() {
        // The shape the daemon answered on hardware for launch_app + pause,
        // which used to read "steps: 0 action · 1 pause".
        let request = json!({"steps": [
            {"kind": "action", "action": {"type": "launch_app", "bundle": "com.apple.Preferences"}},
            {"kind": "pause", "ms": 800}
        ]});
        let mut body = bluetooth_batch();
        body["steps"] = json!([
            {"index": 0, "kind": "action", "ok": true},
            {"index": 1, "kind": "pause", "ok": true}
        ]);
        label_action_steps(&mut body, &request);
        assert_eq!(body["steps"][0]["action"], "launch_app");
        assert!(body["steps"][1].get("action").is_none());
        let text = batch(&body).unwrap();
        assert!(text.contains("2/2 steps · 1 applied"), "{text}");
        assert!(text.contains("steps: #1 launch_app · #2 pause"), "{text}");
    }

    #[test]
    fn a_batch_with_a_delta_reads_as_the_change() {
        let mut body = bluetooth_batch();
        body["delta"] = json!({
            "added": [{"index": 3, "element": {"kind": "Switch", "label": "蓝牙", "value": "1", "depth": 14}}],
            "changed": [], "removed": [{"index": 9}], "unchanged": 40
        });
        let text = batch(&body).unwrap();
        assert!(text.contains("+ #3 [Switch] \"蓝牙\" value=1"), "{text}");
        assert!(text.contains("- 1 removed · = 40 unchanged"), "{text}");
        assert!(
            !text.contains("AirDrop"),
            "the delta stands in for the whole tree: {text}"
        );
    }

    #[test]
    fn a_failed_or_unobserved_batch_keeps_its_json() {
        // A failure's evidence is the whole body (failed_step, applied_actions,
        // retry_safe, the failed step's own detail): never summarised away.
        let failure = json!({
            "ok": false, "error": "expectation_timeout", "failed_step": 1, "completed": 1,
            "applied_actions": 1, "outcome": "applied", "retry_safe": false,
            "steps": [{"index": 0, "kind": "action", "ok": true},
                      {"index": 1, "kind": "wait_for", "ok": false, "error": "expectation_timeout"}],
            "observation": {"snapshot": "S2", "elements": []}
        });
        assert_eq!(batch(&failure), None);
        // Not observed: no screen to render, the daemon's answer stands.
        assert_eq!(
            batch(&json!({"ok": true, "completed": 2, "applied_actions": 1,
                          "steps": [{"index": 0, "kind": "action", "ok": true}]})),
            None
        );
    }
}

#[cfg(test)]
mod value_preview_tests {
    use super::*;
    #[test]
    fn explicit_preview_marker_survives_compact_rows() {
        let row=serde_json::json!({"kind":"TextField","label":"Draft","value":"PREFIX","value_truncated":true});
        let rendered=row_line(0,&row,true);assert!(rendered.contains("PREFIX")&&rendered.contains("value_truncated"));
        let short=serde_json::json!({"kind":"TextField","label":"Draft","value":"short"});assert!(!row_line(0,&short,true).contains("value_truncated"));
    }
}
