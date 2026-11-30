//! Shared validation for explicit element read plans.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub scope: Option<String>,
    pub since: Option<String>,
    pub read_mode: Option<String>,
    pub max_depth: Option<u32>,
    pub max_nodes: Option<u32>,
}
#[derive(Debug, Clone, Copy)]
pub struct Bounds {
    pub max_depth: u32,
    pub max_nodes: u32,
}
impl Options {
    pub fn validate(&self) -> Result<Option<Bounds>, String> {
        match self.scope.as_deref() {
            None | Some("app" | "interactive" | "focused") => {}
            Some("changed") if self.since.as_deref().is_some_and(|id| !id.is_empty()) => {}
            Some("changed") => {
                return Err("scope=changed requires since from a prior complete read".into())
            }
            _ => return Err("scope must be app, interactive, focused or changed".into()),
        }
        match self.read_mode.as_deref() {
            None | Some("auto") if self.max_depth.is_none() && self.max_nodes.is_none() => Ok(None),
            None | Some("auto") => Err("max_depth/max_nodes require read_mode=bounded".into()),
            Some("bounded") => {
                if self.since.is_some() {
                    return Err(
                        "bounded reads do not support since/deltas; omit since and scope=changed"
                            .into(),
                    );
                }
                let bounds = Bounds {
                    max_depth: self.max_depth.unwrap_or(8),
                    max_nodes: self.max_nodes.unwrap_or(500),
                };
                if !(1..=16).contains(&bounds.max_depth) || !(1..=1500).contains(&bounds.max_nodes)
                {
                    return Err("bounded max_depth must be 1..16 and max_nodes 1..1500".into());
                }
                Ok(Some(bounds))
            }
            _ => Err("read_mode must be auto or bounded".into()),
        }
    }
}
