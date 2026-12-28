//! W3C pointer and key actions, checked in full before anything is sent.

use serde_json::Value;

/// One finger from touching down to lifting: where it is at which
/// millisecond of the gesture. Between two points it moves in a line.
#[derive(Debug, Clone, PartialEq)]
pub struct Stroke {
    pub path: Vec<(f64, (f64, f64))>,
}

/// A touch shorter than this may not count as one.
const SHORTEST: f64 = 60.0;
const LONGEST: f64 = 30_000.0;

impl Stroke {
    pub fn tap(at: (f64, f64)) -> Self {
        Self { path: vec![(0.0, at), (SHORTEST, at)] }
    }

    pub fn start(&self) -> f64 {
        self.path[0].0
    }

    pub fn end(&self) -> f64 {
        self.path[self.path.len() - 1].0
    }

    pub fn moves(&self) -> bool {
        self.path.iter().any(|(_, at)| *at != self.path[0].1)
    }

    pub fn at(&self, time: f64) -> (f64, f64) {
        let after = self.path.iter().position(|(t, _)| *t > time).unwrap_or(self.path.len());
        match (after.checked_sub(1).map(|i| self.path[i]), self.path.get(after)) {
            (None, _) => self.path[0].1,
            (Some((_, at)), None) => at,
            (Some((t0, from)), Some((t1, to))) => {
                let part = (time - t0) / (t1 - t0);
                (from.0 + (to.0 - from.0) * part, from.1 + (to.1 - from.1) * part)
            }
        }
    }
}

/// The touches and the typed characters in a `POST /actions` body.
pub fn read(body: &Value) -> Result<(Vec<Stroke>, String), String> {
    let sources = body["actions"].as_array().ok_or("'actions' must be a list of input sources")?;
    let (mut strokes, mut keys, mut fingers) = (Vec::new(), String::new(), 0);
    for source in sources {
        let actions = source["actions"].as_array().map(Vec::as_slice).unwrap_or_default();
        match source["type"].as_str() {
            Some("pointer") => {
                let made = pointer(actions)?;
                fingers += usize::from(!made.is_empty());
                strokes.extend(made);
            }
            Some("key") => {
                for action in actions.iter().filter(|action| action["type"] == "keyDown") {
                    keys += action["value"].as_str().ok_or("a key needs a 'value'")?;
                }
            }
            Some("none") | None => {}
            Some(other) => return Err(format!("unsupported input source '{other}'")),
        }
    }
    if fingers > 1 {
        return Err("the direct channel has one finger only".into());
    }
    Ok((strokes, keys))
}

fn pointer(actions: &[Value]) -> Result<Vec<Stroke>, String> {
    let (mut time, mut at, mut path, mut strokes) = (0.0, None, Vec::new(), Vec::new());
    for action in actions {
        let lasting = match &action["duration"] {
            Value::Null => 0.0,
            given => given.as_f64().filter(|ms| (0.0..=LONGEST).contains(ms)).ok_or("a 'duration' is not usable")?,
        };
        match action["type"].as_str() {
            Some("pointerMove") => {
                if action.get("origin").is_some_and(|origin| origin != "viewport") {
                    return Err("only the screen can be the origin of a move".into());
                }
                let number = |name: &str| action[name].as_f64().filter(|n| n.is_finite());
                let to = number("x").zip(number("y")).ok_or("a move needs 'x' and 'y'")?;
                time += lasting;
                at = Some(to);
                if !path.is_empty() { path.push((time, to)) }
            }
            Some("pause") => {
                time += lasting;
                if let Some(&(_, at)) = path.last() { path.push((time, at)) }
            }
            Some("pointerDown") => {
                if !path.is_empty() { return Err("the finger is already down".into()) }
                path.push((time, at.ok_or("a touch needs a place first")?));
            }
            Some("pointerUp") => {
                let Some(&(start, _)) = path.first() else { return Err("no finger is down".into()) };
                time = time.max(start + SHORTEST);
                let last = path[path.len() - 1].1;
                path.push((time, last));
                strokes.push(Stroke { path: std::mem::take(&mut path) });
            }
            _ => return Err("unsupported pointer action".into()),
        }
    }
    if !path.is_empty() { return Err("the finger is never lifted".into()) }
    if time > LONGEST { return Err("the gesture takes too long".into()) }
    Ok(strokes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn finger(actions: Value) -> Value {
        json!({"actions": [{"type": "pointer", "actions": actions}]})
    }

    #[test]
    fn a_drag_keeps_its_times_and_places() {
        let body = finger(json!([
            {"type": "pointerMove", "duration": 0, "x": 10, "y": 600},
            {"type": "pointerDown"}, {"type": "pause", "duration": 80},
            {"type": "pointerMove", "duration": 200, "x": 10, "y": 200},
            {"type": "pointerUp"},
        ]));
        let (strokes, keys) = read(&body).unwrap();
        assert!(keys.is_empty() && strokes.len() == 1 && strokes[0].moves());
        let stroke = &strokes[0];
        assert_eq!((stroke.start(), stroke.end()), (0.0, 280.0));
        for (time, y) in [(-1.0, 600.0), (0.0, 600.0), (80.0, 600.0), (180.0, 400.0), (280.0, 200.0), (999.0, 200.0)] {
            assert_eq!(stroke.at(time), (10.0, y), "at {time}");
        }
    }

    #[test]
    fn a_quick_tap_lasts_long_enough_and_a_double_tap_is_two() {
        let tap = json!([{"type": "pointerMove", "x": 1, "y": 2}, {"type": "pointerDown"}, {"type": "pointerUp"},
            {"type": "pause", "duration": 100}, {"type": "pointerDown"}, {"type": "pointerUp"}]);
        let (strokes, _) = read(&finger(tap)).unwrap();
        assert_eq!(strokes[0], Stroke::tap((1.0, 2.0)));
        assert_eq!((strokes[1].start(), strokes[1].end(), strokes.len()), (160.0, 220.0, 2));
    }

    #[test]
    fn keys_are_collected() {
        let body = json!({"actions": [{"type": "key", "actions": [{"type": "keyDown", "value": "\u{E007}"}, {"type": "keyUp", "value": "\u{E007}"}]}]});
        assert_eq!(read(&body).unwrap(), (vec![], "\u{E007}".into()));
    }

    #[test]
    fn what_cannot_be_done_whole_is_refused_whole() {
        let down = json!({"type": "pointerDown"});
        let place = json!({"type": "pointerMove", "x": 1, "y": 1});
        let up = json!({"type": "pointerUp"});
        for bad in [
            json!([down]),
            json!([up]),
            json!([place, down]),
            json!([place, down, down, up]),
            json!([{"type": "pointerMove", "x": 1}, down, up]),
            json!([{"type": "pointerMove", "x": 1, "y": 1, "origin": "pointer"}, down, up]),
            json!([place, down, {"type": "pause", "duration": 60000}, up]),
            json!([place, down, {"type": "pause", "duration": -5}, up]),
            json!([{"type": "pointerCancel"}]),
        ] {
            assert!(read(&finger(bad.clone())).is_err(), "{bad}");
        }
        let one = json!({"type": "pointer", "actions": [place, down, up]});
        assert!(read(&json!({"actions": [one, one]})).unwrap_err().contains("one finger"));
        assert!(read(&json!({"actions": [{"type": "wheel"}]})).is_err());
        assert!(read(&json!({})).is_err());
    }
}
