"""Terms the model retires. The one definition, read by apps/docs-site/check_docs.py and apps/photos/check_approved.py."""
import re

# Declarations and calls of the retired runtime, as they appear in Rust source. Each is a literal string.
SOURCE = [
    'myko_service', 'myko_query', 'myko_report', 'myko_saga', 'myko_external',
    'service =', 'scope_root', 'scoped_by', 'belongs_to', 'owns_many',
    'ScopeId', 'ServiceId', 'ResourceClaim', 'ReplicationSelection', 'ScopeGrant', 'AllowAllAccessPolicy',
    'exec_item_query', 'exec_query', 'exec_report', 'follow_query', 'follow_report', 'watch_items_reactive_in',
    'project_items',
    'AddPeer', 'SetPeerReplication', 'fn scope(', 'fn authority_claims(', '.service::<',
]

# Words the page's main text may not use, as regular expressions. The source terms above are among them.
PROSE = [r'\bquer(y|ies|ying)\b', r'\breports?\b', r'\bsagas?\b', r'\bclients?\b', r'client librar', r'\bbindings?\b',
    r'\bservers?\b', r'\bruntimes\b', r'second runtime', r'\bfederated\b', r'\bscop(e|es|ed)\b', r'\braw events?\b',
    r'\bbundles?\b', r'myko_client_id', r'advertis\w* (a |the )?services?', r'type generation',
    r'generated (TypeScript|client) types', r'wrappers? (around|of) (the|that) runtime',
    r'(TypeScript|Python|C#|C\+\+|Svelte|Vue|Swift) (client|library|libraries|binding|wrapper)'
] + [re.escape(term) for term in SOURCE]
