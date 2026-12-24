//! The rules of sessions: what a person who has no node may do through one.
//!
//! A session rests on four statements of the owner's: itself, the page it was
//! begun on, the login and the provider's keys. A change under it stands
//! while none of the four was withdrawn before it, inside the session's time.
//! A person that does not own the root needs their grant as well. So a
//! session is never worth more than what the person holds.

use myko_entry::{
    Content, Digest, EntryId, IssuerKeys, Login, PrincipalId, PublicKey, Root, Session,
    SessionTerms, SignIn, SignInPage, SignsInFor, Statement, WallTime,
};
use myko_sign_in::token::{BadToken, Claims, check};

use super::{
    Force, Kept, NodeId, Owner, Reads, View, designated_as, hides_the_word_of, named, owner,
    principal, under, votes,
};
use crate::verdict::{Awaiting, Refusal, Verdict};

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
            .ok_or(Verdict::Pending(Awaiting::Statement(session.login)))?,
    })
}

/// The person of a session. A permitted session has one.
pub fn person_of<V: View>(view: &V, session: &Session) -> Option<PrincipalId> {
    match view.kept(&session.login)?.statement()? {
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
) -> Result<(&'a Login, &'a IssuerKeys, Claims), Verdict> {
    let root = Root::Principal(owner.id);
    let not_so = |bad| Verdict::Refused(Refusal::NotSignedIn(bad));
    let (login, keys) = match (
        named(view, &sign_in.login, &root)?,
        named(view, &sign_in.keys, &root)?,
    ) {
        (Statement::Login(login), Statement::IssuerKeys(keys)) => (login, keys),
        _ => return Err(Verdict::Refused(Refusal::NotAStatement)),
    };
    if keys.issuer != page.issuer {
        return Err(not_so(BadToken::Issuer));
    }
    let claims = check(&sign_in.token, keys, &page.client, &nonce.to_string()).map_err(not_so)?;
    if login.issuer != page.issuer || *login.subject != *claims.subject {
        return Err(not_so(BadToken::Account));
    }
    Ok((login, keys, claims))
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
    let (.., claims) = signed_in(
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
    let hosts = owner
        .nodes
        .member(&page.node)
        .is_some_and(|member| member.roles.hosts_proof_page);
    let nonce = content.proof_nonce(&proof.page, &kept.chain, kept.before.as_ref());
    let (login, _, claims) = signed_in(view, proof, page, &nonce, owner).map_err(or_unproven)?;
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

/// Who ends a session.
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
pub fn rests_on(id: EntryId, session: &Session) -> [EntryId; 4] {
    [id, session.terms.page, session.login, session.keys]
}

/// Whether the session `id` allowed `kept` at its point in its chain.
pub fn holds<V: View>(
    view: &V,
    kept: &Kept,
    id: &EntryId,
    now: WallTime,
    reads: &mut Reads,
) -> Force {
    let Some(Statement::Session(session)) = view.kept(id).and_then(Kept::statement) else {
        // A permitted change names a session, so this is never reached.
        return under(view, kept, id, now, reads);
    };
    rests_on(*id, session)
        .iter()
        .fold(Force::Final, |force, on| {
            force.and(under(view, kept, on, now, reads))
        })
}

/// Whether anybody who may end the session `id` signed an entry, under the
/// owner, that this node holds as a header alone.
pub fn hides_an_end<V: View>(view: &V, id: &EntryId) -> bool {
    let Some((began, Statement::Session(session))) = view
        .kept(id)
        .and_then(|kept| Some((kept, kept.statement()?)))
    else {
        return false;
    };
    let theirs = |id: &PrincipalId| hides_the_word_of(view, &began.root, id);
    [began.key, session.terms.key]
        .iter()
        .any(|key| view.hides(&began.root, key))
        || owner(view, &began.root).is_ok_and(|owner| theirs(&owner.id))
        || person_of(view, session).is_some_and(|person| theirs(&person))
}
