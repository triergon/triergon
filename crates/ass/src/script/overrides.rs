//! `[Style.]Field=Value` overrides, libass's `ass_process_force_style`.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use triergon_core::{BudgetVec, Result, WorkBudget};

use super::Script;
use super::info::Header;
use super::style::{Field, Style};
use crate::charge;
use crate::number::header_int;

impl Script {
    /// One override. The value follows the last `=`. Header names set the
    /// header; then the field after the last `.` is set in the style named
    /// before it (ignoring ASCII case), or in every style without a `.`.
    /// Style fields keep their values as written: no `/100` scale, no
    /// alignment conversion, no clamping.
    pub(super) fn apply_override(&mut self, item: &[u8], work: &mut WorkBudget) -> Result<()> {
        let Some(eq) = item.iter().rposition(|&c| c == b'=') else {
            return Ok(());
        };
        let (key, value) = (&item[..eq], &item[eq + 1..]);
        if let Some(header) = Header::settable(|name| name.eq_ignore_ascii_case(key)) {
            self.info.set(header, value);
        }
        let (style, field) = match key.iter().rposition(|&c| c == b'.') {
            Some(dot) => (Some(&key[..dot]), &key[dot + 1..]),
            None => (None, key),
        };
        let Some(field) = Field::named(field).filter(|&f| f != Field::Name) else {
            return Ok(());
        };
        charge(work, self.styles.len())?;
        let applies =
            |target: &Style| style.is_none_or(|name| target.name().eq_ignore_ascii_case(name));
        if field == Field::FontName {
            // Every new name is allocated before any style takes its own.
            let mut renamed = BudgetVec::new(&self.budget);
            for (index, target) in self.styles.iter().enumerate() {
                if applies(target) {
                    let names = target.names_with_font(&self.budget, value)?;
                    renamed.try_push((index, names))?;
                }
            }
            while let Some((index, names)) = renamed.pop() {
                self.styles.as_mut_slice()[index].set_names(names);
            }
            return Ok(());
        }
        for target in self.styles.as_mut_slice() {
            if !applies(target) {
                continue;
            }
            match field {
                Field::AlphaLevel => {
                    let alpha = header_int(value);
                    target.set_alpha(alpha, alpha);
                }
                field => target.assign(field, value),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{Options, Script};
    use triergon_core::Budget;

    #[test]
    fn a_refused_font_name_override_changes_no_style() {
        let budget = Budget::new(1 << 16).unwrap();
        let mut script = Script::new(&budget, &Options::default()).unwrap();
        script
            .process_data(b"[V4+ Styles]\nFormat: Name, Fontname\nStyle: A, One\nStyle: B, Two")
            .unwrap();
        let fonts = |script: &Script| -> Vec<Vec<u8>> {
            let styles = script.styles().iter();
            styles.map(|style| style.font_name().to_vec()).collect()
        };
        let before = fonts(&script);
        // Longer than the names it replaces, so freeing one makes no room for
        // the next.
        let name = [b'x'; 100];
        let item = [b"Fontname=", &name[..]].concat();
        let mut refusals = 0;
        // Each round leaves a little more room, until every name fits.
        for room in (0..).step_by(16) {
            let blocker = budget.reserve(budget.available() - room).unwrap();
            let work = &mut script.limits.work();
            if script.apply_override(&item, work).is_ok() {
                break;
            }
            drop(blocker);
            assert_eq!(fonts(&script), before);
            refusals += 1;
        }
        assert!(refusals > 1);
        assert_eq!(fonts(&script), [name; 3]);
    }
}
