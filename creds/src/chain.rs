//! Ask several credential helpers in order.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use crate::helper::{Credentials, FillContext, Helper, HelperError, HelperOutcome};
use crate::query::Query;

/// A [`Helper`] that asks a list of helpers in order.
///
/// Fill returns the first credentials found. Approve and reject stop at the
/// first helper that returns [`HelperOutcome::Handled`], like upstream's
/// `CredentialHelpers` in `creds/creds.go`.
///
/// A helper whose fill fails doesn't stop the chain, but it isn't asked
/// again, for fill, approve, or reject. Fill logs the error as a
/// `credential fill error: <err>` trace line. If no helper finds
/// credentials, fill returns the last error, as
/// [`HelperError::Shared`]. That includes an error from an earlier fill, so
/// a caller still learns why a helper that's no longer asked failed.
///
/// Approve stops at the first error too, and then rejects the credentials
/// in the helpers before it, so a cache doesn't keep what a later helper
/// refused to store. Reject returns the first error, unless a later helper
/// handles the call.
///
/// Put a [`CachingHelper`] before a [`GitCredentialHelper`] so that
/// `git credential` runs only once per query.
///
/// [`CachingHelper`]: crate::CachingHelper
/// [`GitCredentialHelper`]: crate::GitCredentialHelper
pub struct HelperChain {
    helpers: Vec<Box<dyn Helper>>,
    /// The helpers whose fill failed, by index.
    failed: Mutex<HashSet<usize>>,
    /// The error of the last fill that failed.
    last_failure: Mutex<Option<Arc<HelperError>>>,
}

impl HelperChain {
    /// Build a chain that asks `helpers` in order.
    pub fn new(helpers: Vec<Box<dyn Helper>>) -> Self {
        Self {
            helpers,
            failed: Mutex::new(HashSet::new()),
            last_failure: Mutex::new(None),
        }
    }

    /// The helpers still in use, with their indexes.
    fn active(&self) -> impl Iterator<Item = (usize, &dyn Helper)> {
        let failed = self.failed.lock().unwrap().clone();
        self.helpers
            .iter()
            .enumerate()
            .filter(move |(i, _)| !failed.contains(i))
            .map(|(i, h)| (i, h.as_ref()))
    }

    /// Whether the chain has no helpers.
    ///
    /// Fill on an empty chain always returns `Ok(None)`.
    pub fn is_empty(&self) -> bool {
        self.helpers.is_empty()
    }
}

impl Helper for HelperChain {
    fn fill(&self, query: &Query) -> Result<Option<Credentials>, HelperError> {
        self.fill_with_context(query, &FillContext::default())
    }

    fn fill_with_context(
        &self,
        query: &Query,
        ctx: &FillContext,
    ) -> Result<Option<Credentials>, HelperError> {
        for (i, h) in self.active() {
            match h.fill_with_context(query, ctx) {
                Ok(Some(c)) => return Ok(Some(c)),
                Ok(None) => continue,
                Err(e) => {
                    self.failed.lock().unwrap().insert(i);
                    log::trace!("credential fill error: {}", crate::error::one_line(&e));
                    *self.last_failure.lock().unwrap() = Some(Arc::new(e));
                    continue;
                }
            }
        }
        match self.last_failure.lock().unwrap().clone() {
            Some(e) => Err(HelperError::Shared(e)),
            None => Ok(None),
        }
    }

    fn approve(&self, query: &Query, creds: &Credentials) -> Result<HelperOutcome, HelperError> {
        let mut earlier: Vec<&dyn Helper> = Vec::new();
        for (_, h) in self.active() {
            match h.approve(query, creds) {
                Ok(HelperOutcome::Handled) => return Ok(HelperOutcome::Handled),
                Ok(HelperOutcome::Continue) => earlier.push(h),
                Err(e) => {
                    for h in earlier {
                        let _ = h.reject(query, creds);
                    }
                    return Err(e);
                }
            }
        }
        Ok(HelperOutcome::Continue)
    }

    fn reject(&self, query: &Query, creds: &Credentials) -> Result<HelperOutcome, HelperError> {
        let mut first_err = None;
        for (_, h) in self.active() {
            match h.reject(query, creds) {
                Ok(HelperOutcome::Handled) => return Ok(HelperOutcome::Handled),
                Ok(HelperOutcome::Continue) => continue,
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(HelperOutcome::Continue),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct StaticHelper {
        answer: Option<Credentials>,
        approves: Mutex<Vec<(Query, Credentials)>>,
        rejects: Mutex<Vec<(Query, Credentials)>>,
    }

    impl Helper for StaticHelper {
        fn fill(&self, _q: &Query) -> Result<Option<Credentials>, HelperError> {
            Ok(self.answer.clone())
        }
        fn approve(&self, q: &Query, c: &Credentials) -> Result<HelperOutcome, HelperError> {
            self.approves.lock().unwrap().push((q.clone(), c.clone()));
            Ok(HelperOutcome::Handled)
        }
        fn reject(&self, q: &Query, c: &Credentials) -> Result<HelperOutcome, HelperError> {
            self.rejects.lock().unwrap().push((q.clone(), c.clone()));
            Ok(HelperOutcome::Handled)
        }
    }

    fn q() -> Query {
        Query {
            protocol: "https".into(),
            host: "h".into(),
            path: Vec::new(),
        }
    }

    #[test]
    fn fill_returns_first_match() {
        let chain = HelperChain::new(vec![
            Box::new(StaticHelper {
                answer: None,
                ..Default::default()
            }),
            Box::new(StaticHelper {
                answer: Some(Credentials::new("u", "p")),
                ..Default::default()
            }),
        ]);
        assert_eq!(chain.fill(&q()).unwrap(), Some(Credentials::new("u", "p")));
    }

    #[test]
    fn approve_stops_at_first_handled() {
        // The cache returns Continue on the first approve, so a helper
        // after it would run, and Handled on the second, so it wouldn't.
        let cache = crate::CachingHelper::new();
        let chain = HelperChain::new(vec![Box::new(cache)]);
        let c = Credentials::new("u", "p");
        assert_eq!(chain.approve(&q(), &c).unwrap(), HelperOutcome::Continue);
        assert_eq!(chain.approve(&q(), &c).unwrap(), HelperOutcome::Handled);
    }

    /// A helper that counts its calls, and fails those named in `fails`.
    #[derive(Default)]
    struct Counting {
        fails: &'static [&'static str],
        calls: std::sync::Arc<Mutex<Vec<&'static str>>>,
    }

    impl Counting {
        fn call(&self, name: &'static str) -> Result<HelperOutcome, HelperError> {
            self.calls.lock().unwrap().push(name);
            if self.fails.contains(&name) {
                return Err(HelperError::Other(format!("{name} failed").into()));
            }
            Ok(HelperOutcome::Continue)
        }
    }

    impl Helper for Counting {
        fn fill(&self, _q: &Query) -> Result<Option<Credentials>, HelperError> {
            self.call("fill").map(|_| None)
        }
        fn approve(&self, _q: &Query, _c: &Credentials) -> Result<HelperOutcome, HelperError> {
            self.call("approve")
        }
        fn reject(&self, _q: &Query, _c: &Credentials) -> Result<HelperOutcome, HelperError> {
            self.call("reject")
        }
    }

    #[test]
    fn helper_whose_fill_failed_is_not_asked_again() {
        let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
        let chain = HelperChain::new(vec![
            Box::new(Counting {
                fails: &["fill"],
                calls: calls.clone(),
            }),
            Box::new(StaticHelper {
                answer: Some(Credentials::new("u", "p")),
                ..Default::default()
            }),
        ]);
        let c = Credentials::new("u", "p");
        assert_eq!(chain.fill(&q()).unwrap(), Some(c.clone()));
        assert_eq!(chain.fill(&q()).unwrap(), Some(c.clone()));
        chain.approve(&q(), &c).unwrap();
        chain.reject(&q(), &c).unwrap();
        assert_eq!(*calls.lock().unwrap(), ["fill"]);
    }

    /// A fill that finds nothing because a helper failed before, and isn't
    /// asked again, returns that helper's error.
    #[test]
    fn fill_after_a_failed_helper_returns_its_error() {
        let chain = HelperChain::new(vec![Box::new(Counting {
            fails: &["fill"],
            ..Default::default()
        })]);
        for _ in 0..2 {
            let err = chain.fill(&q()).unwrap_err();
            assert!(matches!(err, HelperError::Shared(_)), "{err:?}");
            assert_eq!(err.to_string(), "fill failed");
        }
        assert_eq!(HelperChain::new(Vec::new()).fill(&q()).unwrap(), None);
    }

    #[test]
    fn failed_approve_is_rolled_back_in_earlier_helpers() {
        let cache = crate::CachingHelper::new();
        let c = Credentials::new("u", "p");
        let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
        let after = std::sync::Arc::new(Mutex::new(Vec::new()));
        let chain = HelperChain::new(vec![
            Box::new(cache),
            Box::new(Counting {
                fails: &["approve"],
                calls: calls.clone(),
            }),
            Box::new(Counting {
                fails: &[],
                calls: after.clone(),
            }),
        ]);
        assert!(chain.approve(&q(), &c).is_err());
        // The cache forgot the credentials, so it has nothing to fill
        // with, and the helper after the failed one wasn't asked.
        assert_eq!(chain.fill(&q()).unwrap(), None);
        assert_eq!(*calls.lock().unwrap(), ["approve", "fill"]);
        assert_eq!(*after.lock().unwrap(), ["fill"]);
    }

    #[test]
    fn is_empty_without_helpers() {
        assert!(HelperChain::new(Vec::new()).is_empty());
        assert!(!HelperChain::new(vec![Box::new(StaticHelper::default())]).is_empty());
    }
}
