//! The app-session refresh loop: renews Heimdall sessions before they lapse
//! and revokes any whose custody changed.

use crate::{
    app_session::{AppSessionOwner, RefreshRefusal},
    heimdall::{self, HeimdallDenied, SessionRefresher, VerificationUnavailable},
};
use anyhow::Context;
use chrono::Utc;
use std::{collections::HashMap, time::Duration};
use tokio::sync::Mutex;

const SESSION_REFRESH_PERIOD: Duration = Duration::from_secs(60);

/// Runs `refresh_due_sessions` once per `SESSION_REFRESH_PERIOD` for as long
/// as the daemon serves. The receipts it holds are Heimdall refreshes already
/// spent upstream whose verification could not yet be judged.
pub(crate) async fn run_refresh_loop(
    sessions: &Mutex<AppSessionOwner>,
    heimdall: &(impl SessionRefresher + ?Sized),
) -> anyhow::Result<()> {
    let mut interval = tokio::time::interval(SESSION_REFRESH_PERIOD);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut unverified = HashMap::new();
    loop {
        interval.tick().await;
        refresh_due_sessions(sessions, heimdall, &mut unverified).await?;
    }
}

/// One pass of the refresh loop over every session due for refresh.
/// `unverified` holds, per session, a receipt Heimdall issued for a refresh
/// that is already spent upstream but whose signing keys could not be
/// fetched: the next pass verifies it instead of refreshing again.
async fn refresh_due_sessions(
    sessions: &Mutex<AppSessionOwner>,
    heimdall: &(impl SessionRefresher + ?Sized),
    unverified: &mut HashMap<String, heimdall::AuthCompletionReceipt>,
) -> anyhow::Result<()> {
    let candidates = sessions
        .lock()
        .await
        .sessions_due_for_refresh(Utc::now(), chrono::Duration::minutes(2))
        .context("app-session refresh scan lost custody")?;
    unverified.retain(|cookie_hash, _| {
        candidates
            .iter()
            .any(|candidate| &candidate.cookie_hash == cookie_hash)
    });
    for candidate in candidates {
        let completion = match unverified.remove(&candidate.cookie_hash) {
            Some(completion) => completion,
            None => {
                let idempotency =
                    crate::app_session::refresh_idempotency_key(&candidate.refresh_claim);
                match heimdall.refresh(&candidate.refresh_claim, &idempotency).await {
                    Ok(value) => value,
                    Err(error) if error.downcast_ref::<HeimdallDenied>().is_some() => {
                        // Heimdall refused this refresh claim: it can never succeed.
                        tracing::warn!(%error, "Heimdall denied the refresh; revoking the local session");
                        let mut sessions = sessions.lock().await;
                        if let Err(revoke_error) =
                            sessions.revoke_cookie_hash(&candidate.cookie_hash)
                        {
                            return Err(revoke_error)
                                .context("denied Heimdall refresh could not revoke local custody");
                        }
                        continue;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "Heimdall refresh transport unavailable");
                        continue;
                    }
                }
            }
        };
        let verified = match heimdall.verify_refresh(completion.clone()).await {
            Ok(value) => value,
            Err(error) if error.downcast_ref::<VerificationUnavailable>().is_some() => {
                // The claim is spent upstream and the receipt may be genuine:
                // keep it and verify again on the next pass.
                tracing::warn!(%error, "Heimdall refresh receipt could not be verified yet");
                unverified.insert(candidate.cookie_hash.clone(), completion);
                continue;
            }
            Err(error) => {
                tracing::warn!(%error, "Heimdall refresh receipt was invalid");
                let mut sessions = sessions.lock().await;
                if let Err(revoke_error) = sessions.revoke_cookie_hash(&candidate.cookie_hash) {
                    return Err(revoke_error)
                        .context("invalid Heimdall refresh could not revoke local custody");
                }
                continue;
            }
        };
        if verified.heimdall_session_id() != candidate.heimdall_session_id
            || crate::app_session::secret_hash(&format!(
                "heimdall-account:{}",
                verified.account_id()
            )) != candidate.account_subject_hash
        {
            tracing::warn!("Heimdall refresh changed local session custody");
            let mut sessions = sessions.lock().await;
            if let Err(revoke_error) = sessions.revoke_cookie_hash(&candidate.cookie_hash) {
                return Err(revoke_error)
                    .context("changed Heimdall custody could not revoke local session");
            }
            continue;
        }
        let mut sessions = sessions.lock().await;
        if let Err(error) =
            sessions.apply_refresh(&candidate.cookie_hash, candidate.access_revision, verified)
        {
            if !sessions.is_healthy() {
                return Err(error).context("app-session refresh commit lost custody");
            }
            tracing::warn!(%error, "local app session refused Heimdall refresh");
            // The refresh claim is spent upstream, so a receipt that went
            // backwards leaves nothing to retry. A session that merely moved
            // is newer state: the next scan decides.
            if error.downcast_ref::<RefreshRefusal>()
                == Some(&RefreshRefusal::RevisionWentBackwards)
                && let Err(revoke_error) = sessions.revoke_cookie_hash(&candidate.cookie_hash)
            {
                return Err(revoke_error)
                    .context("backwards Heimdall refresh could not revoke local session");
            }
        }
    }
    Ok(())
}

/// Idunn publishes Expected and starts the unit before it observes the
/// running process on a later tick and publishes the activation
/// (Idunn/src/control_plane.rs). Until that activation exists, Odin refuses

/// queue and records the claim and idempotency key it was sent.
#[cfg(test)]
mod refresh_loop_tests {
    use super::*;
    use crate::heimdall::{AuthCompletionReceipt, HeimdallClient, VerifiedSessionRefresh};
    use anyhow::bail;
    use std::{collections::VecDeque, sync::Mutex as StdMutex};

    enum Reply {
        Deny,
        Timeout,
        Receipt { revision: u64, claim: &'static str },
        /// A receipt for the same claim but another Heimdall session.
        OtherSession,
        /// A receipt for the same claim but another account.
        OtherAccount,
    }

    /// What `verify_refresh` answers; an empty queue accepts the receipt.
    enum Verdict {
        /// The signing keys could not be fetched.
        Unavailable,
        /// The receipt positively fails verification.
        Invalid,
    }

    #[derive(Default)]
    struct ScriptedHeimdall {
        replies: StdMutex<VecDeque<Reply>>,
        verdicts: StdMutex<VecDeque<Verdict>>,
        verifications: StdMutex<usize>,
        /// While answering a refresh, apply a newer revision to this store,
        /// as a concurrent refresh of the same session would.
        moving: Option<std::sync::Arc<Mutex<AppSessionOwner>>>,
        pending: StdMutex<Option<VerifiedSessionRefresh>>,
        calls: StdMutex<Vec<(String, String)>>,
        /// Verify receipts with this real client, against the access token
        /// each receipt carries, instead of from the verdict queue.
        real: Option<(HeimdallClient, String)>,
    }

    impl ScriptedHeimdall {
        fn answering(replies: Vec<Reply>) -> Self {
            Self {
                replies: StdMutex::new(replies.into()),
                ..Self::default()
            }
        }

        fn verifying(mut self, verdicts: Vec<Verdict>) -> Self {
            self.verdicts = StdMutex::new(verdicts.into());
            self
        }

        fn verifying_for_real(mut self, client: HeimdallClient, token: String) -> Self {
            self.real = Some((client, token));
            self
        }

        fn verifications(&self) -> usize {
            *self.verifications.lock().unwrap()
        }

        fn calls(&self) -> Vec<(String, String)> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl SessionRefresher for ScriptedHeimdall {
        async fn refresh(
            &self,
            refresh_token: &str,
            idempotency_key: &str,
        ) -> anyhow::Result<AuthCompletionReceipt> {
            self.calls
                .lock()
                .unwrap()
                .push((refresh_token.into(), idempotency_key.into()));
            if let Some(sessions) = &self.moving {
                let mut sessions = sessions.lock().await;
                let candidate = sessions
                    .sessions_due_for_refresh(Utc::now(), chrono::Duration::minutes(2))
                    .unwrap()
                    .remove(0);
                sessions
                    .apply_refresh(
                        &candidate.cookie_hash,
                        candidate.access_revision,
                        VerifiedSessionRefresh::fixture(
                            "operator-account",
                            "heimdall-session",
                            candidate.access_revision + 1,
                            Utc::now() + chrono::Duration::seconds(90),
                            Utc::now() + chrono::Duration::days(1),
                            "claim-moved",
                        ),
                    )
                    .unwrap();
            }
            match self.replies.lock().unwrap().pop_front().expect("scripted reply") {
                Reply::Deny => Err(HeimdallDenied {
                    diagnostics: "Idempotency key was reused".into(),
                }
                .into()),
                Reply::Timeout => bail!("Heimdall private command timed out"),
                reply @ (Reply::Receipt { .. } | Reply::OtherSession | Reply::OtherAccount) => {
                    let (account, session, revision, claim) = match reply {
                        Reply::OtherSession => ("operator-account", "other-session", 1, "claim-1"),
                        Reply::OtherAccount => ("other-account", "heimdall-session", 1, "claim-1"),
                        Reply::Receipt { revision, claim } => {
                            ("operator-account", "heimdall-session", revision, claim)
                        }
                        _ => unreachable!("matched above"),
                    };
                    *self.pending.lock().unwrap() = Some(VerifiedSessionRefresh::fixture(
                        account,
                        session,
                        revision,
                        Utc::now() + chrono::Duration::seconds(90),
                        Utc::now() + chrono::Duration::days(1),
                        claim,
                    ));
                    Ok(AuthCompletionReceipt {
                        status: "authenticated".into(),
                        handle: None,
                        error: None,
                        account: None,
                        session: None,
                        access_token: self.real.as_ref().map(|(_, token)| token.clone()),
                        refresh_token: None,
                        refresh: None,
                        shared_capabilities: Vec::new(),
                    })
                }
            }
        }

        async fn verify_refresh(
            &self,
            completion: AuthCompletionReceipt,
        ) -> anyhow::Result<VerifiedSessionRefresh> {
            *self.verifications.lock().unwrap() += 1;
            if let Some((client, _)) = &self.real {
                return client.verify_refresh(completion).await;
            }
            match self.verdicts.lock().unwrap().pop_front() {
                Some(Verdict::Unavailable) => {
                    Err(VerificationUnavailable::new("timed out").into())
                }
                Some(Verdict::Invalid) => bail!("Heimdall access token signature is invalid"),
                None => Ok(self.pending.lock().unwrap().take().expect("scripted receipt")),
            }
        }
    }

    /// A store holding one live session at `revision` whose access expires in
    /// a minute, so every pass finds it due.
    fn due_session(
        revision: u64,
    ) -> (tempfile::TempDir, std::sync::Arc<Mutex<AppSessionOwner>>, String) {
        let directory = tempfile::tempdir().unwrap();
        let key = directory.path().join("session.key");
        std::fs::write(&key, [23_u8; 32]).unwrap();
        let mut owner = AppSessionOwner::open(directory.path().join("sessions.cc"), &key).unwrap();
        let cookie = owner
            .create_session(heimdall::VerifiedSessionAdmission::fixture(
                "operator-account",
                "heimdall-session",
                revision,
                Utc::now() + chrono::Duration::seconds(60),
                Utc::now() + chrono::Duration::days(1),
                "claim-0",
            ))
            .unwrap();
        (directory, std::sync::Arc::new(Mutex::new(owner)), cookie)
    }

    /// One refresh pass with no receipt carried over from an earlier one.
    async fn pass(sessions: &Mutex<AppSessionOwner>, heimdall: &ScriptedHeimdall) {
        refresh_due_sessions(sessions, heimdall, &mut HashMap::new())
            .await
            .unwrap();
    }

    async fn is_live(sessions: &Mutex<AppSessionOwner>, cookie: &str) -> bool {
        sessions
            .lock()
            .await
            .account_for_cookie(cookie, Utc::now())
            .unwrap()
            .is_some()
    }

    #[derive(Clone, Default)]
    struct Captured(std::sync::Arc<StdMutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
        type Writer = Captured;

        fn make_writer(&'a self) -> Captured {
            self.clone()
        }
    }

    #[tokio::test]
    async fn a_real_refresh_at_an_equal_revision_is_applied_and_the_session_stays_live() {
        let (_directory, sessions, cookie) = due_session(1);
        let heimdall = ScriptedHeimdall::answering(vec![
            Reply::Receipt { revision: 1, claim: "claim-1" },
            Reply::Timeout,
        ]);
        pass(&sessions, &heimdall).await;
        assert!(is_live(&sessions, &cookie).await);
        // The wrapped claim is the receipt's: the next refresh spends it.
        pass(&sessions, &heimdall).await;
        assert_eq!(heimdall.calls()[1].0, "claim-1");
        assert!(is_live(&sessions, &cookie).await);
    }

    #[tokio::test]
    async fn a_retry_of_the_same_refresh_sends_the_same_key() {
        let (_directory, sessions, cookie) = due_session(1);
        let heimdall = ScriptedHeimdall::answering(vec![Reply::Timeout, Reply::Timeout]);
        pass(&sessions, &heimdall).await;
        pass(&sessions, &heimdall).await;
        let calls = heimdall.calls();
        assert_eq!(calls.len(), 2, "a transport failure leaves the session offered");
        assert_eq!(calls[0], calls[1]);
        assert!(is_live(&sessions, &cookie).await);
    }

    #[tokio::test]
    async fn the_refresh_after_a_successful_one_sends_a_new_key() {
        let (_directory, sessions, _cookie) = due_session(1);
        let heimdall = ScriptedHeimdall::answering(vec![
            Reply::Receipt { revision: 1, claim: "claim-1" },
            Reply::Timeout,
        ]);
        pass(&sessions, &heimdall).await;
        pass(&sessions, &heimdall).await;
        let calls = heimdall.calls();
        assert_ne!(calls[0].1, calls[1].1);
        assert!(calls.iter().all(|(claim, key)| !key.contains(claim)));
    }

    #[tokio::test]
    async fn a_receipt_with_a_lower_revision_is_refused_and_the_session_revoked() {
        let (_directory, sessions, cookie) = due_session(2);
        let heimdall = ScriptedHeimdall::answering(vec![
            Reply::Receipt { revision: 1, claim: "claim-1" },
            Reply::Timeout,
        ]);
        pass(&sessions, &heimdall).await;
        assert!(!is_live(&sessions, &cookie).await);
        pass(&sessions, &heimdall).await;
        assert_eq!(heimdall.calls().len(), 1, "a revoked session is not offered again");
    }

    #[tokio::test]
    async fn a_receipt_for_another_session_or_account_revokes_the_local_session() {
        for reply in [Reply::OtherSession, Reply::OtherAccount] {
            let (_directory, sessions, cookie) = due_session(1);
            let heimdall = ScriptedHeimdall::answering(vec![reply]);
            pass(&sessions, &heimdall).await;
            assert!(!is_live(&sessions, &cookie).await);
        }
    }

    #[tokio::test]
    async fn a_heimdall_denial_revokes_the_session_and_it_is_not_offered_again() {
        let (_directory, sessions, cookie) = due_session(1);
        let heimdall = ScriptedHeimdall::answering(vec![Reply::Deny, Reply::Timeout]);
        pass(&sessions, &heimdall).await;
        assert!(!is_live(&sessions, &cookie).await);
        pass(&sessions, &heimdall).await;
        assert_eq!(heimdall.calls().len(), 1);
    }

    #[tokio::test]
    async fn a_local_refusal_logs_the_clause_that_fired() {
        let (_directory, sessions, _cookie) = due_session(2);
        let heimdall = ScriptedHeimdall::answering(vec![Reply::Receipt {
            revision: 1,
            claim: "claim-1",
        }]);
        let captured = Captured::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(captured.clone())
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        pass(&sessions, &heimdall).await;
        let logged = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert!(
            logged.contains("refresh receipt revision went backwards"),
            "{logged}"
        );
    }

    #[tokio::test]
    async fn a_receipt_whose_keys_were_unavailable_is_kept_and_applied_on_the_next_pass() {
        let (_directory, sessions, cookie) = due_session(1);
        let heimdall = ScriptedHeimdall::answering(vec![
            Reply::Receipt { revision: 1, claim: "claim-1" },
            Reply::Timeout,
        ])
        .verifying(vec![Verdict::Unavailable]);
        let mut unverified = HashMap::new();
        refresh_due_sessions(&sessions, &heimdall, &mut unverified).await.unwrap();
        assert!(is_live(&sessions, &cookie).await, "unavailable keys do not revoke");
        assert_eq!(unverified.len(), 1);
        refresh_due_sessions(&sessions, &heimdall, &mut unverified).await.unwrap();
        assert_eq!(heimdall.calls().len(), 1, "the spent claim is not sent again");
        assert_eq!(heimdall.verifications(), 2);
        assert!(unverified.is_empty(), "an applied receipt is not kept");
        assert!(is_live(&sessions, &cookie).await);
        // The applied receipt's claim is the one the next refresh spends.
        refresh_due_sessions(&sessions, &heimdall, &mut unverified).await.unwrap();
        assert_eq!(heimdall.calls()[1].0, "claim-1");
        assert_eq!(heimdall.verifications(), 2, "the receipt was applied once");
    }

    #[tokio::test]
    async fn a_receipt_that_positively_fails_verification_revokes_and_is_not_kept() {
        let (_directory, sessions, cookie) = due_session(1);
        let heimdall = ScriptedHeimdall::answering(vec![
            Reply::Receipt { revision: 1, claim: "claim-1" },
            Reply::Timeout,
        ])
        .verifying(vec![Verdict::Invalid]);
        let mut unverified = HashMap::new();
        refresh_due_sessions(&sessions, &heimdall, &mut unverified).await.unwrap();
        assert!(!is_live(&sessions, &cookie).await);
        assert!(unverified.is_empty());
        refresh_due_sessions(&sessions, &heimdall, &mut unverified).await.unwrap();
        assert_eq!(heimdall.calls().len(), 1);
        assert_eq!(heimdall.verifications(), 1);
    }

    #[tokio::test]
    async fn a_kept_receipt_for_a_session_that_is_gone_is_dropped() {
        let (_directory, sessions, cookie) = due_session(1);
        let heimdall = ScriptedHeimdall::answering(vec![Reply::Receipt {
            revision: 1,
            claim: "claim-1",
        }])
        .verifying(vec![Verdict::Unavailable]);
        let mut unverified = HashMap::new();
        refresh_due_sessions(&sessions, &heimdall, &mut unverified).await.unwrap();
        assert_eq!(unverified.len(), 1);
        let cookie_hash = unverified.keys().next().unwrap().clone();
        sessions.lock().await.revoke_cookie_hash(&cookie_hash).unwrap();
        refresh_due_sessions(&sessions, &heimdall, &mut unverified).await.unwrap();
        assert!(unverified.is_empty());
        assert!(!is_live(&sessions, &cookie).await);
        assert_eq!(heimdall.verifications(), 1);
    }

    #[tokio::test]
    async fn a_session_that_moved_while_refreshing_is_not_revoked() {
        let (_directory, sessions, cookie) = due_session(1);
        let mut heimdall = ScriptedHeimdall::answering(vec![Reply::Receipt {
            revision: 1,
            claim: "claim-1",
        }]);
        heimdall.moving = Some(sessions.clone());
        pass(&sessions, &heimdall).await;
        assert!(is_live(&sessions, &cookie).await);
        // The newer state wins: the next refresh spends its claim, not the
        // stale receipt's.
        heimdall.moving = None;
        heimdall.replies.lock().unwrap().push_back(Reply::Timeout);
        pass(&sessions, &heimdall).await;
        assert_eq!(heimdall.calls()[1].0, "claim-moved");
    }

    #[tokio::test]
    async fn a_receipt_with_a_higher_revision_is_applied() {
        let (_directory, sessions, cookie) = due_session(1);
        let heimdall = ScriptedHeimdall::answering(vec![
            Reply::Receipt { revision: 2, claim: "claim-1" },
            Reply::Receipt { revision: 1, claim: "claim-2" },
        ]);
        pass(&sessions, &heimdall).await;
        assert!(is_live(&sessions, &cookie).await);
        // The session now sits at revision 2, so a revision-1 receipt is
        // backwards.
        pass(&sessions, &heimdall).await;
        assert_eq!(heimdall.calls()[1].0, "claim-1");
        assert!(!is_live(&sessions, &cookie).await);
    }

    /// Lets the loop under test run everything that is ready, without moving
    /// the paused clock.
    async fn settle() {
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_refresh_loop_runs_a_pass_every_sixty_seconds_and_keeps_going() {
        let (_directory, sessions, _cookie) = due_session(1);
        let heimdall = ScriptedHeimdall::answering((0..64).map(|_| Reply::Timeout).collect());
        let observed = async {
            settle().await;
            assert_eq!(heimdall.calls().len(), 1, "the first pass runs at once");
            tokio::time::advance(Duration::from_millis(59_999)).await;
            settle().await;
            assert_eq!(heimdall.calls().len(), 1, "no pass before sixty seconds");
            tokio::time::advance(Duration::from_millis(1)).await;
            settle().await;
            assert_eq!(heimdall.calls().len(), 2, "the second pass at sixty seconds");
            for passes in 3..=12 {
                tokio::time::advance(Duration::from_secs(60)).await;
                settle().await;
                assert_eq!(heimdall.calls().len(), passes);
            }
        };
        tokio::select! {
            ran = run_refresh_loop(&sessions, &heimdall) => panic!("the loop returned: {ran:?}"),
            () = observed => {}
        }
    }

    /// A refresh receipt verified by the real client against `issuer_url`,
    /// whose key-set fetch fails. Returns whether the session stayed live,
    /// how many receipts were kept, and the log the pass wrote.
    async fn pass_through_real_verification(issuer_url: &str) -> (bool, usize, String) {
        let (_directory, sessions, cookie) = due_session(1);
        let client = HeimdallClient::fixture().with_issuer(issuer_url);
        let token = heimdall::test_issuer::signed_token(issuer_url);
        let heimdall = ScriptedHeimdall::answering(vec![Reply::Receipt {
            revision: 1,
            claim: "claim-1",
        }])
        .verifying_for_real(client, token);
        let captured = Captured::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(captured.clone())
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let mut unverified = HashMap::new();
        refresh_due_sessions(&sessions, &heimdall, &mut unverified).await.unwrap();
        let logged = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        (is_live(&sessions, &cookie).await, unverified.len(), logged)
    }

    #[tokio::test]
    async fn a_key_fetch_failure_in_the_real_verification_keeps_the_session_and_the_receipt() {
        let failing = heimdall::test_issuer::Issuer::start(heimdall::test_issuer::Answer::ServerError)
            .await;
        for issuer_url in [heimdall::test_issuer::Issuer::closed_url(), failing.url.clone()] {
            let (live, kept, logged) = pass_through_real_verification(&issuer_url).await;
            assert!(live, "{issuer_url}: a key-fetch failure signed the session out");
            assert_eq!(kept, 1, "{issuer_url}: the spent receipt was not kept");
            assert!(logged.contains("could not be verified yet"), "{logged}");
        }
    }

    #[tokio::test]
    async fn the_unverified_warning_names_the_error_class_and_no_url() {
        let canary = format!("{}/canary-q7x1", heimdall::test_issuer::Issuer::closed_url());
        let (_, _, logged) = pass_through_real_verification(&canary).await;
        assert!(logged.contains("could not connect"), "{logged}");
        for leaked in [canary.as_str(), "canary-q7x1", "127.0.0.1", "jwks.json"] {
            assert!(!logged.contains(leaked), "{leaked} leaked into the log: {logged}");
        }
    }
}
