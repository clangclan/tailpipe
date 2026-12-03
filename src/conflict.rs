//! What to do when a file already exists on the receiving side with different content
//! (spec §8a). The receiver finds the conflicts; the client's policy decides them.

use std::sync::Arc;

/// Text of the error a session ends with when the user declines to decide.
pub const CANCELLED: &str = "cancelled by the user";

/// A file that would overwrite an existing, different file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// Relative path (as in the manifest).
    pub rel: String,
    pub src_size: u64,
    pub src_mtime_ns: i64,
    pub dst_size: u64,
    pub dst_mtime_ns: i64,
}

/// Decides a whole list of conflicts at once. `Ok(v)`: overwrite `c[i]` where `v[i]` is true,
/// skip the others. `Err(reason)`: end the session with `reason` (e.g. [`CANCELLED`]).
pub type Resolver = Arc<dyn Fn(&[Conflict]) -> Result<Vec<bool>, String> + Send + Sync>;

/// The client's policy for conflicts.
#[derive(Clone, Default)]
pub enum OnConflict {
    /// Overwrite without asking (what servers older than tailpipe always did).
    #[default]
    Overwrite,
    /// Keep every existing file.
    Skip,
    /// Ask, once per session, with the full list.
    Ask(Resolver),
}

impl OnConflict {
    /// True when the receiver must report conflicts instead of overwriting.
    pub fn asks(&self) -> bool {
        !matches!(self, OnConflict::Overwrite)
    }

    /// Decide `c`: one bool per conflict, true = overwrite.
    pub fn resolve(&self, c: &[Conflict]) -> Result<Vec<bool>, String> {
        match self {
            OnConflict::Overwrite => Ok(vec![true; c.len()]),
            OnConflict::Skip => Ok(vec![false; c.len()]),
            OnConflict::Ask(r) => {
                let v = r(c)?;
                if v.len() != c.len() {
                    return Err(format!("the conflict resolver answered {} of {} files", v.len(), c.len()));
                }
                Ok(v)
            }
        }
    }
}

impl std::fmt::Debug for OnConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            OnConflict::Overwrite => "Overwrite",
            OnConflict::Skip => "Skip",
            OnConflict::Ask(_) => "Ask",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(rel: &str) -> Conflict {
        Conflict { rel: rel.into(), src_size: 1, src_mtime_ns: 2, dst_size: 3, dst_mtime_ns: 4 }
    }

    #[test]
    fn policies_decide_every_file() {
        let list = [c("a"), c("b")];
        assert_eq!(OnConflict::Overwrite.resolve(&list).unwrap(), [true, true]);
        assert_eq!(OnConflict::Skip.resolve(&list).unwrap(), [false, false]);
        let pick_b = OnConflict::Ask(Arc::new(|c: &[Conflict]| Ok(c.iter().map(|x| x.rel == "b").collect())));
        assert_eq!(pick_b.resolve(&list).unwrap(), [false, true]);
        let short = OnConflict::Ask(Arc::new(|_: &[Conflict]| Ok(vec![true])));
        assert!(short.resolve(&list).is_err());
        let cancel = OnConflict::Ask(Arc::new(|_: &[Conflict]| Err(CANCELLED.to_string())));
        assert_eq!(cancel.resolve(&list).unwrap_err(), CANCELLED);
        assert!(!OnConflict::Overwrite.asks() && OnConflict::Skip.asks() && pick_b.asks());
        assert_eq!(format!("{pick_b:?}"), "Ask");
    }
}
