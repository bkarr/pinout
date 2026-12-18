//! Instance selectors (spec §8.4), resolved against the slots that exist
//! when the command is handled.

use super::{Qualifier, Selector};
use crate::app::Core;
use crate::event::SlotId;
use crate::slot::Slot;

impl Core {
    fn var_matches(&self, s: &Slot, name: &str, value: &str) -> bool {
        let Some(scope) = s.scope else {
            return s
                .overrides
                .get(name)
                .is_some_and(|t| t.value.render().is_ok_and(|r| r == value));
        };
        let Some(scopes) = self.group_rt(s.group).map(|g| &g.scopes) else {
            return false;
        };
        scopes
            .overrides(scope)
            .any(|(n, t)| n == name && t.value.render().is_ok_and(|r| r == value))
            || scopes
                .pins(scope)
                .any(|(_, n, t)| n == name && t.value.render().is_ok_and(|r| r == value))
    }

    /// The slots a selector names, in group and index order. `*` leaves
    /// tool groups out. A pid matches only the current generation's
    /// process. An error says why nothing matched (C-1b).
    pub fn select(&self, selector: &Selector) -> Result<Vec<SlotId>, String> {
        let ids: Vec<SlotId> = match selector {
            Selector::All => self
                .groups
                .iter()
                .filter(|g| !g.tool)
                .flat_map(|g| g.slots.iter().copied())
                .collect(),
            Selector::Group { name, qualifier } => {
                let Some(g) = self.groups.iter().find(|g| g.name == *name) else {
                    return Err(format!("no group `{name}`"));
                };
                g.slots
                    .iter()
                    .copied()
                    .filter(|id| {
                        let Some(s) = self.slots.get(id) else {
                            return false;
                        };
                        match qualifier {
                            None => true,
                            Some(Qualifier::Pid(p)) => s.pid == Some(*p),
                            Some(Qualifier::Index(i)) => s.index == *i,
                            Some(Qualifier::Var { name, value }) => {
                                self.var_matches(s, name, value)
                            }
                        }
                    })
                    .collect()
            }
        };
        if ids.is_empty() {
            Err("the selector matches no instance".to_owned())
        } else {
            Ok(ids)
        }
    }
}
