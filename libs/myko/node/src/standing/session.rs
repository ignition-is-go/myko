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
//! An end takes nothing from what a voter confirmed before it learned of the
//! end. A receipt names the ends that count at its signer, so the set of
//! entries says who had learned of what, and no arrival or date does.
//!
//! The entry that states a session counts past a fork of its signer's chain
//! too. The person signed in for the terms, and the server that signs the entry
//! could fork its chain to take back every session it stated.
//!
//! A proof is evidence with a date that its maker chose. So its date alone
//! proves nothing here. A voter judges it once, by its own clock, and the
//! entry stands on that voter's word.

use std::{collections::BTreeSet, sync::Arc};

use myko_entry::{
    ActsBy, CONTROL, Content, Digest, EntryId, Login, PrincipalId, PublicKey, Root, Session,
    SessionTerms, SignIn, SignInPage, SignsInFor, Span, Statement, WallTime,
};
use myko_sign_in::token::{BadToken, Claims, check, unexpected_claim};

use super::{
    Admission, Body, Cut, Daters, Force, Kept, NodeId, Owner, Reads, Rests, Spares, View, admit,
    before_it_links, confirmed, counts, designated_as, doubt, in_force, in_spans, is_past_fork,
    link, named, owner, permit, principal, removals, uncut, votes, voting_keys, vouched_waiting,
    waiting,
};
use crate::verdict::{Awaiting, Lapse, Refusal, SessionOver, Verdict};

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
    // NOTE(ts): what lies under another root is told apart from what proves
    // nothing. A walk treats it as an entry that this node does not hold.
    let or_unproven = |verdict| match verdict {
        Verdict::Pending(_) | Verdict::Refused(Refusal::UnderAnotherRoot { .. }) => verdict,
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

/// Every end of the session that `id` states: the removals of any statement
/// of its terms, and of what each of those rests on.
///
/// The removals are permitted, and nothing asks whether they are in force.
/// So a fork of the signer's chain undoes no end.
///
/// A removal of a provider's keys that only another statement of the same
/// terms names says so in [`Cut::since`]. Whoever stated that one ended the
/// session.
fn ends<'a, V: View>(view: &'a V, id: &EntryId) -> Vec<Cut<'a>> {
    ends_among(view, id, |on| removals(view, on))
}

/// The ends of the session `id` that the one removal `removing` makes.
pub fn ends_by<'a, V: View>(view: &'a V, id: &EntryId, removing: &'a Kept) -> Vec<Cut<'a>> {
    let removed = removing.removes();
    ends_among(view, id, |on| {
        Cut::of(removing)
            .filter(|_| removed.as_ref() == Some(on))
            .into_iter()
            .collect()
    })
}

fn ends_among<'a, V: View>(
    view: &'a V,
    id: &EntryId,
    removals: impl Fn(&EntryId) -> Vec<Cut<'a>>,
) -> Vec<Cut<'a>> {
    let own = stated(view, id).map(|session| session.keys);
    view.same_session(id)
        .into_iter()
        .filter_map(|same| Some((same, stated(view, &same)?)))
        .flat_map(|(same, session)| {
            let since = view.kept(&same).filter(|_| own != Some(session.keys));
            rests_on(same, session).map(|on| (on, since.filter(|_| on == session.keys)))
        })
        .flat_map(|(on, since)| {
            removals(&on).into_iter().map(move |cut| Cut {
                since,
                is_end: true,
                ..cut
            })
        })
        .collect()
}

/// The keys whose word may end a session.
struct Enders {
    /// Those that end it by their word alone: its own key, the one that began
    /// it, and those of its owner's and its person's voters.
    alone: BTreeSet<PublicKey>,
    /// Those of the other sessions of its owner and its person. What they sign
    /// ends it once a voter accepted the proof in it, and not before.
    with_a_voter: BTreeSet<PublicKey>,
}

/// Who may end the session `id`. A person whose founding this node lacks has
/// nodes that it cannot name.
fn enders<V: View>(view: &V, id: &EntryId, owner: Owner<'_>) -> Enders {
    let session = stated(view, id);
    let people = || {
        let person = session.and_then(|session| person_of(view, session));
        person.into_iter().chain([owner.id])
    };
    let alone: BTreeSet<PublicKey> = view
        .same_session(id)
        .iter()
        .filter_map(|same| view.kept(same))
        .map(|began| began.key)
        .chain(session.map(|session| session.terms.key))
        .chain(people().flat_map(|id| {
            principal(view, &id)
                .into_iter()
                .flat_map(|founding| voting_keys(&founding.nodes))
        }))
        .collect();
    let with_a_voter = people()
        .flat_map(|id| view.session_keys(&owner.id, &id))
        .filter(|key| !alone.contains(key))
        .collect();
    Enders {
        alone,
        with_a_voter,
    }
}

/// What a receipt that covers something signed in the session `id` names as
/// its ends: every entry that makes one, so that everybody can read what its
/// signer knew.
///
/// An end is known once it counts. This node then holds it whole, with all
/// that it needs, and whoever may end the session signed it. A header, and an
/// end that waits for another entry or for the word of a voter, is no end yet.
/// If a receipt named those, a server could show the header of an end early,
/// and take away with its content, at a time of its own choice, all that the
/// voters confirmed between.
pub fn known_ends<V: View>(view: &V, id: &EntryId) -> Vec<EntryId> {
    view.same_session(id)
        .iter()
        .flat_map(|same| ends(view, same))
        .flat_map(|cut| std::iter::once(cut.removing.id).chain(cut.since.map(|since| since.id)))
        .collect()
}

/// Whether the entry that is removed, for all this node can tell, states the
/// session `id` again. It does not hold that entry, or not what it says, or it
/// holds one of the same terms that nothing permits yet.
fn may_state<V: View>(view: &V, removed: Option<&Kept>, id: &EntryId) -> bool {
    removed.is_none_or(|kept| {
        kept.is_hidden()
            || match (kept.statement(), stated(view, id)) {
                (Some(Statement::Session(other)), Some(session)) => other.terms == session.terms,
                _ => false,
            }
    })
}

/// The entry that keeps this node from judging `removal`, which is in its
/// chain. An end made in a session waits for each statement that the session
/// or its proof names, such as the keys of a provider.
fn before_it_is_judged<V: View>(view: &V, removal: &Kept) -> Option<EntryId> {
    doubt(view, removal)?;
    let mut at = removal;
    loop {
        if let Some(before) = before_it_links(view, at) {
            return Some(before);
        }
        let on = match permit(view, at) {
            Err(Verdict::Pending(Awaiting::Statement(on))) => on,
            Err(Verdict::Refused(Refusal::UnderAnotherRoot { statement })) => {
                return Some(statement);
            }
            _ => return Some(at.id),
        };
        let Some(statement) = view.kept(&on) else {
            return Some(on);
        };
        // A header waits for its own content.
        if statement.id == at.id || statement.is_hidden() {
            return Some(on);
        }
        at = statement;
    }
}

/// The entry that an end of the session `id` waits for, when this node holds
/// that end, or a header that may be one, and `spares` leaves it a say.
///
/// NOTE(ts): an end made through another session is among these once a voter
/// accepted its proof. Old keys of a provider can make one that no voter
/// accepts. A removal by a key that this node cannot place is not among them
/// either. It may be of a node of the session's person, whose founding is not
/// here, and it may be of anybody.
pub fn awaited<V: View>(
    view: &V,
    id: &EntryId,
    owner: Owner<'_>,
    spares: &Spares<'_, V>,
) -> Option<EntryId> {
    let root = Root::Principal(owner.id);
    let on: BTreeSet<EntryId> = view
        .same_session(id)
        .into_iter()
        .filter_map(|same| Some(rests_on(same, stated(view, &same)?)))
        .flatten()
        .collect();
    let unlinked = |kept: &Kept| (!view.is_linked(&kept.id)).then(|| before_it_links(view, kept));
    let enders = enders(view, id, owner);
    let ends = waiting(view, &root, enders.alone.into_iter())
        .chain(vouched_waiting(
            view,
            &root,
            enders.with_a_voter.into_iter(),
        ))
        .filter(|end| !spares.from(end));
    ends.into_iter().find_map(|removal| {
        let waits = unlinked(removal);
        // It never links, so it never says anything.
        if waits == Some(None) {
            return None;
        }
        let judged = || before_it_is_judged(view, removal);
        let Some(removed) = removal.removes().filter(|removed| !on.contains(removed)) else {
            return waits
                .flatten()
                .or_else(|| judged().filter(|_| !removal.is_hidden()));
        };
        // NOTE(ts): an entry of another root counts as one that is not held.
        let stated = view.kept(&removed).filter(|it| it.root == root);
        if !may_state(view, stated, id) {
            return None;
        }
        let Some(stated) = stated else {
            return waits.flatten().or(Some(removed));
        };
        match unlinked(stated) {
            Some(None) => None,
            stated => waits.or(stated).flatten().or_else(judged),
        }
    })
}

/// Whether the session `id` allowed `kept` at its point in its chain, and in
/// the time of the session.
pub fn holds<V: View>(
    view: &V,
    kept: &Kept,
    id: &EntryId,
    now: WallTime,
    reads: &mut Reads,
) -> Force {
    let (force, span) = allows(view, kept, id, reads);
    force.and(in_spans(
        view,
        kept,
        &[(id, span)],
        Daters::Voters,
        now,
        reads,
    ))
}

/// Whether the session `id` allowed `kept` at its point in its chain, whenever
/// that was, and the span that the session gives.
///
/// Every end cuts what [`uncut`] says. After a fork of the session's key,
/// whatever the root, only what a receipt of a voter covers stands, since a
/// fork says nothing of which entries came before it. The entries from the
/// fork up need a majority, as in any chain.
pub fn allows<V: View>(view: &V, kept: &Kept, id: &EntryId, reads: &mut Reads) -> (Force, Span) {
    let doubtful = Rests {
        session: Some(*id),
        ..Rests::NOBODY
    };
    let set_aside = |statement| Force::lapsed(Lapse::SetAside { statement }, doubtful);
    let Some(session) = stated(view, id) else {
        // A permitted change names a session, so this is never reached.
        return (set_aside(*id), Span::default());
    };
    let ends = ends(view, id);
    let rests = if ends.is_empty() {
        doubtful
    } else {
        // It stands by what the voters named, and a header may be a receipt
        // that names more.
        doubtful.or(Rests::VOTERS)
    };
    let mut force = uncut(view, kept, &ends, reads).and(Force {
        rests,
        ..Force::FINAL
    });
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
    (force, Statement::Session(session.clone()).span())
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

/// Why the session `id` holds no more at `now`. `None` while it holds.
///
/// A person who signs out of a session whose time is over signed out.
pub fn over<V: View>(view: &V, id: &EntryId, now: WallTime) -> Option<SessionOver> {
    if holds_now(view, id, now) {
        return None;
    }
    let Some(session) = stated(view, id).filter(|_| view.is_permitted(id)) else {
        return Some(SessionOver::Unknown);
    };
    let person = person_of(view, session);
    let is_the_owners = |key: &PublicKey| {
        view.kept(id)
            .and_then(|kept| owner(view, &kept.root).ok())
            .is_some_and(|owner| person != Some(owner.id) && votes(owner.nodes, key))
    };
    let ends = ends(view, id);
    let is_withdrawn = view.is_key_forked(&session.terms.key)
        || ends.iter().any(|cut| is_the_owners(&cut.removing.key))
        || rests_on(*id, session)
            .iter()
            .any(|on| !view.kept(on).is_some_and(|on| in_force(view, on)));
    Some(if is_withdrawn {
        SessionOver::Withdrawn
    } else if ends.is_empty() {
        SessionOver::Expired
    } else {
        SessionOver::SignedOut
    })
}

/// An entry under the owner that this node holds as a header alone, that may
/// end the session `id`, and that `spares` leaves a say.
pub fn hidden_end<V: View>(
    view: &V,
    id: &EntryId,
    owner: Owner<'_>,
    spares: &Spares<'_, V>,
) -> Option<EntryId> {
    let root = Root::Principal(owner.id);
    let enders = enders(view, id, owner);
    let alone = enders.alone.iter();
    let with_a_voter = enders.with_a_voter.iter();
    alone
        .flat_map(|key| view.all_hidden_in(&root, key))
        .chain(with_a_voter.flat_map(|key| view.vouched_hidden_in(&root, key)))
        .find(|hidden| view.kept(hidden).is_some_and(|hidden| !spares.from(hidden)))
}
