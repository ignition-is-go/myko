//! The rules of sessions: what a person who has no node may do through one.
//!
//! A session is its terms, whichever entry states them. It rests on four
//! statements of the owner's: itself, the page it was begun on, the login and
//! the provider's keys. A change under it stands while none of the four was
//! withdrawn before it, inside the session's time. A person that does not own
//! the root needs their grant as well. So a session is never worth more than
//! what the person holds.
//!
//! Ending is final. An end counts as soon as it is permitted, and permission
//! only grows. So neither a fork of its signer's chain nor another statement
//! of the same terms brings a session back.
//!
//! A proof is evidence with a date that its maker chose. So its date alone
//! proves nothing here. A voter judges it once, by its own clock, and the
//! entry stands on that voter's word.

use std::{collections::BTreeSet, sync::Arc};

use myko_entry::{
    ActsBy, CONTROL, Content, Digest, EntryId, Login, PrincipalId, PublicKey, Removal, Root,
    Session, SessionTerms, SignIn, SignInPage, SignsInFor, Statement, WallTime,
};
use myko_sign_in::token::{BadToken, Claims, check, unexpected_claim};

use super::{
    Admission, Body, Force, Kept, NodeId, Owner, Reads, Rests, View, admit, confirmed, counts,
    designated_as, hidden_word_of, in_force, in_span, is_past_fork, leaves, link, named, owner,
    permit, principal, removals, votes,
};
use crate::verdict::{Awaiting, Lapse, Refusal, Verdict};

/// A session that the signer of an entry holds the key of.
pub struct Used<'a> {
    pub terms: &'a SessionTerms,
    pub person: PrincipalId,
}

/// The session `id` of the root's owner, when `kept` is signed with its key.
pub fn used<'a, V: View>(
    view: &'a V,
    kept: &Kept,
    id: &EntryId,
    owner: Owner<'_>,
) -> Result<Used<'a>, Verdict> {
    let Statement::Session(session) = named(view, id, &Root::Principal(owner.id))? else {
        return Err(Verdict::Refused(Refusal::NotAStatement));
    };
    if session.terms.key != kept.key {
        return Err(Verdict::Refused(Refusal::NotTheSessionKey));
    }
    Ok(Used {
        terms: &session.terms,
        person: person_of(view, session)
            .ok_or(Verdict::Pending(Awaiting::Statement(session.terms.login)))?,
    })
}

/// The person of a session. A permitted session has one.
pub fn person_of<V: View>(view: &V, session: &Session) -> Option<PrincipalId> {
    match view.kept(&session.terms.login)?.statement()? {
        Statement::Login(login) => Some(login.principal),
        _ => None,
    }
}

fn page<'a, V: View>(
    view: &'a V,
    id: &EntryId,
    owner: Owner<'_>,
) -> Result<&'a SignInPage, Verdict> {
    match named(view, id, &Root::Principal(owner.id))? {
        Statement::SignInPage(page) => Ok(page),
        _ => Err(Verdict::Refused(Refusal::NotAStatement)),
    }
}

/// Whose sign-in this is, when it was made on `page` for `nonce`. It reads
/// what the owner stated and the token, and calls nobody.
fn signed_in<'a, V: View>(
    view: &'a V,
    sign_in: &SignIn,
    page: &SignInPage,
    nonce: &Digest,
    owner: Owner<'_>,
) -> Result<(&'a Login, Claims), Verdict> {
    let root = Root::Principal(owner.id);
    let not_so = |bad| Verdict::Refused(Refusal::NotSignedIn(bad));
    let (Statement::Login(login), Statement::IssuerKeys(keys)) = (
        named(view, &sign_in.login, &root)?,
        named(view, &sign_in.keys, &root)?,
    ) else {
        return Err(Verdict::Refused(Refusal::NotAStatement));
    };
    if keys.issuer != page.issuer {
        return Err(not_so(BadToken::Issuer));
    }
    let claims = check(&sign_in.token, keys, &page.client, &nonce.to_string()).map_err(not_so)?;
    if login.issuer != page.issuer || *login.subject != *claims.subject {
        return Err(not_so(BadToken::Account));
    }
    Ok((login, claims))
}

/// Whether a session is what a person signed in for, on a page of the node
/// that signs the session.
pub fn signed_in_for<V: View>(
    view: &V,
    kept: &Kept,
    session: &Session,
    owner: Owner<'_>,
) -> Result<(), Verdict> {
    let page = page(view, &session.terms.page, owner)?;
    let SignsInFor::Sessions { longest } = page.signs_in_for else {
        return Err(Verdict::Refused(Refusal::NotAStatement));
    };
    if NodeId::of_first_key(&kept.key) != page.node
        && !designated_as(owner.nodes, &page.node, &kept.key)
    {
        return Err(Verdict::Refused(Refusal::NotTheirStatement));
    }
    let (_, claims) = signed_in(
        view,
        &session.sign_in(),
        page,
        &session.terms.nonce(),
        owner,
    )?;
    if session.terms.not_after.0 > claims.issued.0.saturating_add(longest.0) {
        return Err(Verdict::Refused(Refusal::SessionTooLong));
    }
    Ok(())
}

/// Whether the person of a session said this one thing themselves: they
/// signed in for it on a proof page of the owner's, and the provider asked
/// for them when they did.
pub fn proven<V: View>(
    view: &V,
    kept: &Kept,
    content: &Content,
    proof: Option<&SignIn>,
    owner: Owner<'_>,
    used: &Used<'_>,
) -> Result<(), Verdict> {
    let unproven = || Verdict::Refused(Refusal::NoFreshProof);
    let proof = proof.ok_or_else(unproven)?;
    let or_unproven = |verdict| match verdict {
        Verdict::Pending(_) => verdict,
        _ => unproven(),
    };
    let page = page(view, &proof.page, owner).map_err(or_unproven)?;
    let SignsInFor::Proofs { within } = page.signs_in_for else {
        return Err(unproven());
    };
    // NOTE(ts): the node that serves the session runs in the browser while the
    // person is there, so its own page would prove nothing against it. An
    // owner with one node has no other.
    let is_the_edge = self::page(view, &used.terms.page, owner)
        .map_err(or_unproven)?
        .node
        == page.node;
    let hosts = (!is_the_edge || is_alone(owner))
        && owner
            .nodes
            .member(&page.node)
            .is_some_and(|member| member.roles.hosts_proof_page);
    let nonce = content.proof_nonce(
        (&proof.page, &proof.login),
        &kept.chain,
        kept.before.as_ref(),
    );
    let (login, claims) = signed_in(view, proof, page, &nonce, owner).map_err(or_unproven)?;
    if hosts
        && login.principal == used.person
        && claims.person_was_there(within)
        && claims.issued <= used.terms.not_after
    {
        Ok(())
    } else {
        Err(unproven())
    }
}

fn is_alone(owner: Owner<'_>) -> bool {
    owner.nodes.members().len() == 1
}

/// The session and the proof of an entry that needs one.
fn proof_of(kept: &Kept) -> Option<(&EntryId, Option<&SignIn>)> {
    match &kept.body {
        Body::Read(Content::Through(through)) => Some((&through.session, through.proof.as_deref())),
        Body::Read(Content::Change(change)) if &*change.ty.package == CONTROL => match &change.by {
            ActsBy::Session { session, proof, .. } => Some((session, proof.as_deref())),
            _ => None,
        },
        _ => None,
    }
}

/// The acceptances of the proof in `kept` by voters of its own root. Whoever
/// founds a root votes there, and has no word here.
fn acceptances<'a, V: View>(view: &'a V, kept: &Kept) -> impl Iterator<Item = &'a Kept> {
    view.proofs_accepted(&kept.id)
        .into_iter()
        .filter_map(|id| view.kept(&id))
        .filter(|accepted| accepted.root == kept.root)
}

/// Whether a voter accepted the proof in `kept`, where it needs one.
pub fn accepted<V: View>(view: &V, kept: &Kept) -> Result<(), Verdict> {
    if proof_of(kept).is_none() || acceptances(view, kept).next().is_some() {
        Ok(())
    } else {
        Err(Verdict::Pending(Awaiting::ProofAcceptance(kept.id)))
    }
}

/// The acceptance that a permitted entry with a proof stands on.
pub struct Acceptance {
    pub statement: EntryId,
    pub is_in_force: bool,
    /// It sits past a fork of its signer's chain, and so does every other.
    pub is_past_fork: bool,
}

/// The best acceptance of the proof in `kept`. `None` when it needs none.
pub fn acceptance<V: View>(view: &V, kept: &Kept) -> Option<Acceptance> {
    proof_of(kept)?;
    acceptances(view, kept)
        .map(|accepted| Acceptance {
            statement: accepted.id,
            is_in_force: counts(view, accepted),
            is_past_fork: is_past_fork(view, accepted),
        })
        .min_by_key(|one| (!one.is_in_force, one.is_past_fork, one.statement))
}

/// Whether the statement `id` is in force and nobody withdrew it. A
/// withdrawal counts past a fork too, as the end of a session does.
pub fn is_current<V: View>(view: &V, id: &EntryId) -> bool {
    view.is_permitted(id)
        && view.kept(id).is_some_and(|kept| in_force(view, kept))
        && view.removals_of(id).is_empty()
}

/// Whether this node holds a withdrawal of the statement `id` by somebody who
/// may withdraw it, in whatever state. One may wait for the entry before it,
/// or for a voter to accept its proof.
///
/// `judged` is the entry the question is asked for. When that is a withdrawal
/// too, those that wait for a voter do not count: two of them would keep each
/// other waiting for good, and to accept one only takes away.
///
/// NOTE(ts): one that waits for anything else does not count, since a stranger
/// can sign an entry that waits for good.
fn is_withdrawn<V: View>(view: &V, id: &EntryId, judged: &Kept) -> bool {
    withdrawals(view, id, judged).next().is_some()
}

fn withdrawals<'a, V: View>(
    view: &'a V,
    id: &EntryId,
    judged: &'a Kept,
) -> impl Iterator<Item = &'a Kept> {
    view.removals_said(id)
        .into_iter()
        .filter_map(|removal| view.kept(&removal))
        .filter(|removal| match permit(view, removal) {
            Ok(()) => removal.id != judged.id,
            Err(Verdict::Pending(Awaiting::ProofAcceptance(_))) => judged.removes().is_none(),
            Err(_) => false,
        })
}

/// What was withdrawn of what the proof in `kept` and its session rest on. The
/// session counts too, but for its own key, which only signs out.
pub fn withdrawn_since<V: View>(view: &V, kept: &Kept) -> Vec<EntryId> {
    let Some((id, proof)) = proof_of(kept) else {
        return Vec::new();
    };
    let session = stated(view, id);
    let ended = |session: &Session| {
        withdrawals(view, id, kept).any(|removal| removal.key != session.terms.key)
    };
    let mut on: Vec<EntryId> = proof
        .into_iter()
        .flat_map(|proof| [proof.page, proof.login, proof.keys])
        .chain(
            session
                .into_iter()
                .flat_map(|session| [session.terms.page, session.terms.login, session.keys]),
        )
        .filter(|on| is_withdrawn(view, on, kept))
        .chain(session.filter(|session| ended(session)).map(|_| *id))
        .collect();
    on.sort_unstable();
    on.dedup();
    on
}

/// Whether a voter that knows what `view` holds accepts the proof in `kept`
/// at `now`. `serves_sessions` says whether a node has a page for them.
///
/// This is the one place where the age of a proof is judged.
pub fn acceptable<V: View>(
    view: &V,
    kept: &Kept,
    serves_sessions: impl Fn(&NodeId) -> bool,
    now: WallTime,
) -> Result<(), Verdict> {
    let refused = |refusal: Refusal| Err(Verdict::Refused(refusal));
    link(view, kept)?;
    // The checks as they stand for any arrival, but for the word asked here.
    match admit(view, kept) {
        Admission::Permitted | Admission::Not(Verdict::Pending(Awaiting::ProofAcceptance(_))) => {}
        Admission::Unnamed(verdict) | Admission::Not(verdict) => return Err(verdict),
    }
    let Some((session, Some(proof))) = proof_of(kept) else {
        return refused(Refusal::NothingToAccept);
    };
    let ended = view
        .same_session(session)
        .into_iter()
        .filter_map(|same| Some(rests_on(same, stated(view, &same)?)))
        .flatten()
        .any(|on| is_withdrawn(view, &on, kept));
    if ended || !holds_now(view, session, now) {
        return refused(Refusal::SessionOver);
    }
    for statement in [proof.page, proof.login, proof.keys] {
        if !is_current(view, &statement) || is_withdrawn(view, &statement, kept) {
            return refused(Refusal::SignInWithdrawn { statement });
        }
    }
    let owner = owner(view, &kept.root).map_err(Verdict::Pending)?;
    let page = page(view, &proof.page, owner)?;
    let (SignsInFor::Proofs { within }, Body::Read(content)) = (page.signs_in_for, &kept.body)
    else {
        return refused(Refusal::NoFreshProof);
    };
    if serves_sessions(&page.node) && !is_alone(owner) {
        return refused(Refusal::NoFreshProof);
    }
    let nonce = content.proof_nonce(
        (&proof.page, &proof.login),
        &kept.chain,
        kept.before.as_ref(),
    );
    let (_, claims) = signed_in(view, proof, page, &nonce, owner)?;
    // NOTE(ts): a date ahead of this clock would let its maker keep the
    // proof until then, so the limit runs both ways.
    if claims
        .person_seen
        .is_none_or(|seen| now.0.abs_diff(seen.0) > within.0)
    {
        return refused(Refusal::StaleProof);
    }
    Ok(())
}

/// Why no node keeps `content`: a token in it says more than a sign-in needs,
/// or is no token. Either may name a person, and an entry is kept for good.
pub fn breach(content: &Content) -> Option<Refusal> {
    let session = |statement: &Statement| match statement {
        Statement::Session(session) => Some(Arc::clone(&session.token)),
        _ => None,
    };
    let proof = |proof: &Option<Box<SignIn>>| proof.as_ref().map(|proof| Arc::clone(&proof.token));
    let tokens = match content {
        Content::Statement(statement) => [session(statement), None],
        Content::Through(through) => [session(&through.statement), proof(&through.proof)],
        Content::Change(change) => match &change.by {
            ActsBy::Session { proof: with, .. } => [proof(with), None],
            _ => return None,
        },
        _ => return None,
    };
    tokens
        .into_iter()
        .flatten()
        .find_map(|token| match unexpected_claim(&token) {
            Ok(None) => None,
            Ok(Some(claim)) => Some(Refusal::UnexpectedClaim { claim }),
            Err(bad) => Some(Refusal::NotSignedIn(bad)),
        })
}

/// Who ends a session.
#[derive(Clone, Copy)]
pub enum Ends<'a> {
    Key(&'a PublicKey),
    Person(PrincipalId),
}

/// Whether `by` may end the session `id`: its own key when the person signs
/// out, the node that began it when the provider says so, a voter of the
/// owner, and the person, from a node of theirs or through another session.
pub fn may_end<V: View>(
    view: &V,
    id: &EntryId,
    session: &Session,
    owner: Owner<'_>,
    by: Ends<'_>,
) -> Result<(), Verdict> {
    let refused = Err(Verdict::Refused(Refusal::NotTheirStatement));
    let person = person_of(view, session);
    match by {
        Ends::Person(ends) if ends == owner.id || Some(ends) == person => Ok(()),
        Ends::Person(_) => refused,
        Ends::Key(key) => {
            if *key == session.terms.key
                || view.kept(id).is_some_and(|began| began.key == *key)
                || votes(owner.nodes, key)
            {
                return Ok(());
            }
            let Some(person) = person else {
                return refused;
            };
            match principal(view, &person) {
                Some(founding) if votes(&founding.nodes, key) => Ok(()),
                Some(_) => refused,
                None => Err(Verdict::Pending(Awaiting::Founding(Root::Principal(
                    person,
                )))),
            }
        }
    }
}

/// The statements a session rests on, itself first.
pub const fn rests_on(id: EntryId, session: &Session) -> [EntryId; 4] {
    [id, session.terms.page, session.terms.login, session.keys]
}

fn stated<'a, V: View>(view: &'a V, id: &EntryId) -> Option<&'a Session> {
    match view.kept(id)?.statement()? {
        Statement::Session(session) => Some(session),
        _ => None,
    }
}

/// One end of a session: the removal, and the entry that made it one when the
/// removal is of a provider's keys that only another statement of the same
/// terms names. Whoever stated that one ended the session.
struct End<'a> {
    removal: (&'a Kept, &'a Removal),
    since: Option<&'a Kept>,
}

/// Every end of the session that `id` states: the removals of any statement
/// of its terms, and of what each of those rests on.
///
/// The removals are permitted, and nothing asks whether they are in force.
/// So a fork of the signer's chain undoes no end.
fn ends<'a, V: View>(view: &'a V, id: &EntryId) -> Vec<End<'a>> {
    ends_among(view, id, |on| removals(view, on))
}

fn ends_among<'a, V: View>(
    view: &'a V,
    id: &EntryId,
    removals: impl Fn(&EntryId) -> Vec<(&'a Kept, &'a Removal)>,
) -> Vec<End<'a>> {
    let own = stated(view, id).map(|session| session.keys);
    view.same_session(id)
        .into_iter()
        .filter_map(|same| Some((same, stated(view, &same)?)))
        .flat_map(|(same, session)| {
            let since = view.kept(&same).filter(|_| own != Some(session.keys));
            rests_on(same, session).map(|on| (on, since.filter(|_| on == session.keys)))
        })
        .flat_map(|(on, since)| {
            removals(&on)
                .into_iter()
                .map(move |removal| End { removal, since })
        })
        .collect()
}

/// Whether the session `id` allowed `kept` at its point in its chain.
///
/// Every end cuts what it does not reach, but for what [`leaves`] says. After
/// a fork of the session's key, whatever the root, only what a receipt of a
/// voter covers stands, since a fork says nothing of which entries came
/// before it. The entries from the fork up need a majority, as in any chain.
pub fn holds<V: View>(
    view: &V,
    kept: &Kept,
    id: &EntryId,
    now: WallTime,
    reads: &mut Reads,
) -> Force {
    let doubtful = Rests {
        session: Some(*id),
        ..Rests::NOBODY
    };
    let set_aside = |statement| Force::lapsed(Lapse::SetAside { statement }, doubtful);
    let Some(session) = stated(view, id) else {
        // A permitted change names a session, so this is never reached.
        return set_aside(*id);
    };
    let mut force = Force {
        rests: doubtful,
        ..Force::FINAL
    };
    for end in ends(view, id) {
        force = force.and(leaves(view, kept, end.removal, end.since, reads));
    }
    if view.is_key_forked(&session.terms.key) {
        force = force.and(if confirmed(view, kept) {
            Force {
                rests: Rests::VOTERS,
                ..Force::FINAL
            }
        } else {
            Force::lapsed(Lapse::KeyForked { session: *id }, Rests::VOTERS)
        });
    }
    for on in rests_on(*id, session) {
        if !view.kept(&on).is_some_and(|on| in_force(view, on)) {
            force = force.and(set_aside(on));
        }
    }
    let span = Statement::Session(session.clone()).span();
    force.and(in_span(view, kept, id, span, now, reads))
}

/// The removals of the statement `id` by whoever may make them, those that
/// wait for the entry before them among these.
///
/// NOTE(ts): one that waits for a voter to accept its proof is left out. Old
/// keys of a provider can prove one, and it would then keep every voter from
/// confirming the work of the session, though each voter refuses it.
fn heard<'a, V: View>(view: &'a V, id: &EntryId) -> Vec<(&'a Kept, &'a Removal)> {
    view.removals_said(id)
        .into_iter()
        .filter_map(|removal| view.kept(&removal))
        .filter(|removal| permit(view, removal).is_ok())
        .filter_map(|removing| match removing.statement()? {
            Statement::Removal(removal) => Some((removing, removal)),
            _ => None,
        })
        .collect()
}

/// Whether `kept` was made in a session, past an end of it that this node
/// holds, and no voter confirmed it before it heard of the end. An entry
/// this node cannot read may be of any of `sessions`, those of its key.
pub fn is_past_an_end<V: View>(view: &V, kept: &Kept, sessions: &BTreeSet<EntryId>) -> bool {
    let is_past = |session: &EntryId| {
        let ends = ends_among(view, session, |on| heard(view, on));
        ends.into_iter().any(|end| {
            leaves(view, kept, end.removal, end.since, &mut Reads::default())
                .lapse
                .is_some()
        })
    };
    match &kept.body {
        Body::Read(Content::Change(change)) => match &change.by {
            ActsBy::Session { session, .. } => is_past(session),
            _ => false,
        },
        _ => kept.is_hidden() && sessions.iter().any(is_past),
    }
}

/// Whether the session `id` holds at `now`: nobody ended it, its key signed
/// no two entries with one number, and its time is not over.
pub fn holds_now<V: View>(view: &V, id: &EntryId, now: WallTime) -> bool {
    let Some(session) = stated(view, id).filter(|_| view.is_permitted(id)) else {
        return false;
    };
    ends(view, id).is_empty()
        && !view.is_key_forked(&session.terms.key)
        && rests_on(*id, session)
            .iter()
            .all(|on| view.kept(on).is_some_and(|on| in_force(view, on)))
        && now <= session.terms.not_after
}

/// An entry under the owner that this node holds as a header alone, signed by
/// somebody who may end the session `id`. The session's own key is one of its
/// person's.
pub fn hidden_end<V: View>(view: &V, id: &EntryId) -> Option<EntryId> {
    let began = view.kept(id)?;
    let Statement::Session(session) = began.statement()? else {
        return None;
    };
    let theirs = |id: &PrincipalId| hidden_word_of(view, &began.root, id);
    view.hidden_in(&began.root, &began.key)
        .or_else(|| theirs(&owner(view, &began.root).ok()?.id))
        .or_else(|| theirs(&person_of(view, session)?))
}
