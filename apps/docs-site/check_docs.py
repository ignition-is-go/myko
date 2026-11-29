import re, sys, os
import html as htmllib
from html.parser import HTMLParser
root = sys.argv[1]
repo=os.path.abspath(os.path.join(root, "..", ".."))
html = open(f"{root}/content/guide.html").read()
rs = open(f"{root}/src/main.rs").read()
css = open(f"{root}/style.css").read()
class P(HTMLParser):
    def __init__(s):
        super().__init__(); s.stack=[]; s.ids=[]; s.hrefs=[]; s.sections=[]; s.items=[]; s.cur=None
    def handle_starttag(s, tag, a):
        a=dict(a)
        if 'id' in a: s.ids.append(a['id'])
        if 'href' in a: s.hrefs.append(a['href'])
        if tag=='section':
            s.cur={'id':a.get('id'),'part':a.get('data-part'),'mk':[], 'slots':0}; s.sections.append(s.cur)
        if 'data-mk' in a and s.cur is not None:
            s.cur['mk'].append(a['data-mk']); s.items.append([a['data-mk'],0])
        if tag=='section': s.open_item=False
        if 'data-mk' in a: s.open_item=True
        if tag=='span' and 'mk' in (a.get('class') or '').split() and s.items and getattr(s,'open_item',False):
            s.items[-1][1]+=1
p=P(); p.feed(html)
ok=True
def fail(m):
    global ok; ok=False; print("FAIL", m)
nav=re.findall(r'NavSection \{\s*id: "([^"]+)"', rs)
sec=[x['id'] for x in p.sections]
if nav!=sec: fail(f"nav {nav} != sections {sec}")
ids=set(p.ids)|{"top"}
if len(p.ids)!=len(set(p.ids)): fail("duplicate ids")
for h in p.hrefs+re.findall(r'href="(#[^"]*)"', rs):
    if h.startswith('#') and h[1:] not in ids: fail(f"dangling link {h}")
valid={'built','partly','not','open'}
for m,slots in p.items:
    if m not in valid: fail(f"bad marker {m}")
    if slots!=1: fail(f"item marker {m} has {slots} pill slots")
for x in p.sections:
    if bool(x['part'])!=bool(x['mk']): fail(f"section {x['id']} lacks part or markers")
for pat in [r'/home/', r'~/', r'Myko [0-9]', r'v6\.', r'PR 160', r'proposal v', r'how the proposal got here', r'feat/federation', r'mason', r'lucid', r'@', r'version [0-9]', r'\bv[0-9]+\.[0-9]']:
    for name,text in [('guide.html',html),('main.rs',rs)]:
        if re.search(pat, text, re.I): fail(f"banned pattern {pat!r} in {name}")
for cls in ['mk-built','mk-partly','mk-not','mk-open','parts','p-claim','evidence','section-mk']:
    if f".{cls}" not in css: fail(f"no css for {cls}")
for name,text in [('guide.html',html),('main.rs',rs),('style.css',css)]:
    if 'mk-note' in text: fail(f"leftover mk-note in {name}")
items_html=re.findall(r'<li[^>]*data-mk="[^"]+"[^>]*>(.{0,60})', html)
for head in items_html:
    if not head.startswith('<p class="p-claim"><span class="mk"></span>'): fail(f"capability does not open with its pill: {head!r}")
def rollup(ms):
    b=ms.count('built'); pa=ms.count('partly'); o=ms.count('open')
    if b==len(ms): return 'built'
    if b or pa: return 'partly'
    if o==len(ms): return 'open'
    return 'not'
parts=[]
for x in p.sections:
    if x['part']:
        r=rollup(x['mk']); parts.append(r)
        print(f"{x['id']:12} {x['part']:34} {r:7} " + ", ".join(f"{x['mk'].count(k)} {k}" for k in ['built','partly','not','open'] if x['mk'].count(k)))
allm=[m for m,_ in p.items]
print("parts:", {k:parts.count(k) for k in valid}, len(parts))
print("rules:", {k:allm.count(k) for k in valid}, len(allm))
IMPL=re.compile(r'<details class="impl" id="([^"]+)">(.*?)</details>', re.S)
impls=list(IMPL.finditer(html))
spans=[(m.start(), m.end()) for m in impls]
def in_impl(pos): return any(a<=pos<b for a,b in spans)
outside=IMPL.sub('', html)
for m in re.finditer(r'<details[^>]*>', html):
    if not m.group(0).startswith('<details class="impl" id="'): fail(f"details element without class impl and id: {m.group(0)!r}")
ORDER=['Today in the code','Intended shape','Hard parts','Order of work','Not yet specified','Evidence']
for m in impls:
    sec_ids=re.findall(r'<section[^>]*id="([^"]+)"', html[:m.start()])
    if m.group(1)!=f"impl-{sec_ids[-1]}": fail(f"implementation details {m.group(1)!r} is not impl-{sec_ids[-1]}")
    body=m.group(2)
    if not body.lstrip().startswith('<summary><span class="impl-tag">Implementation details</span></summary>'):
        fail(f"{m.group(1)} has a different summary")
    heads=re.findall(r'<h4>([^<]+)</h4>', body)
    idx=[ORDER.index(h) if h in ORDER else -1 for h in heads]
    if -1 in idx or idx!=sorted(idx) or len(set(idx))!=len(idx): fail(f"{m.group(1)} headings out of order or unknown: {heads}")
    if 'data-mk' in body: fail(f"{m.group(1)} carries a marker; link to the capability instead")
    after=html[m.end():m.end()+40]
    if not re.match(r'\s*</div>\s*</section>', after): fail(f"{m.group(1)} is not the last part of its section")
    itext=re.sub(r'<[^>]+>',' ',re.sub(r'<pre.*?</pre>','',body,flags=re.S))
    for pat in [r'\bwe\b',r'\bour\b','this site','proposal v','decided',r'\bround\b','forrest',r'\brship\b',r'\bPR\b','branch',r'\b20[0-9]{2}-[0-9]{2}\b',r'\bI\b']:
        mm=re.search(pat,itext)
        if mm: fail(f"banned prose in {m.group(1)} {pat!r}: ...{itext[max(0,mm.start()-40):mm.end()+40]!r}")
cited=[]
PATH=re.compile(r'^(libs|apps|docs)/[A-Za-z0-9_./-]+$')
for m in impls:
    for c in re.finditer(r'<code( data-in="([^"]+)")?>([^<]+)</code>', m.group(2)):
        where, word = c.group(2), htmllib.unescape(c.group(3))
        if where is None:
            if PATH.match(word):
                cited.append(('path', word, ''))
                if not os.path.exists(os.path.join(repo, word)): fail(f"{m.group(1)} cites missing path {word}")
            continue
        p=os.path.join(repo, where)
        if not os.path.exists(p): fail(f"{m.group(1)} cites missing path {where}"); continue
        sym=re.sub(r'(\(\)|!)$','',word).split('::')[-1].split('<')[0].split('(')[0].strip()
        files=[p] if os.path.isfile(p) else [os.path.join(d,f) for d,_,fs in os.walk(p) for f in fs if f.endswith(('.rs','.py','.toml','.swift','.ts'))]
        if not any(sym in open(f, errors='ignore').read() for f in files): fail(f"{m.group(1)}: symbol {sym!r} not found in {where}")
        cited.append(('symbol', sym, where))
if '--list' in sys.argv:
    for kind,a,b in sorted(set(cited)): print(f"  {kind:6} {a} {b}")
print("implementation details:", len(impls), "paths and symbols checked:", len(set(cited)))
text=re.sub(r'<[^>]+>',' ',re.sub(r'<pre.*?</pre>','',outside,flags=re.S))
for pat in [r'\bwe\b',r'\bour\b','this site','proposal','decided',r'\bround',r'model.check','evidence','verified',r'\btests?\b',r'\.rs\b',r':[0-9]+\b(?!\.)','forrest',r'\brship\b',r'\bPR\b','branch','not verified','ignored']:
    m=re.search(pat,text,re.I)
    if m: fail(f"banned prose {pat!r}: ...{text[max(0,m.start()-40):m.end()+40]!r}")
# Outside implementation details the page describes only the model. Each allowed phrase is the one place
# the model itself names a retired term in order to retire it.
RETIRED=[r'\bquer(y|ies|ying)\b', r'\breports?\b', r'\bsagas?\b', r'\bclients?\b', r'client librar', r'\bbindings?\b',
    r'\bservers?\b', r'\bruntimes\b', r'second runtime', r'\bfederated\b', r'\bscop(e|es|ed)\b', r'\braw events?\b', r'\bbundles?\b',
    r'belongs_to', r'owns_many', r'myko_external', r'myko_client_id', r'myko_service', r'myko_query', r'myko_report', r'myko_saga',
    r'scoped_by', r'scope_root', r'advertis\w* (a |the )?services?', r'type generation', r'generated (TypeScript|client) types',
    r'wrappers? (around|of) (the|that) runtime', r'(TypeScript|Python|C#|C\+\+|Svelte|Vue|Swift) (client|library|libraries|binding|wrapper)']
ALLOWED=['There are no sagas.', 'There are no clients.', 'Today, the word also names a bundle of item types.']
aria=' '.join(re.findall(r'(?:aria-label|data-part)="([^"]*)"', outside))
retired_text=' '.join([text, aria, ' '.join(re.findall(r'(?:label|group): (?:Some\()?"([^"]+)"', rs))])
for phrase in ALLOWED:
    if retired_text.count(phrase)!=1: fail(f"allowed retired phrase {phrase!r} appears {retired_text.count(phrase)} times")
    retired_text=retired_text.replace(phrase,' ')
for pat in RETIRED:
    for mm in re.finditer(pat, retired_text, re.I):
        fail(f"retired term {pat!r} outside implementation details: ...{retired_text[max(0,mm.start()-50):mm.end()+50]!r}")
ELISION=re.compile(r"^\s*// \.\.\.$")
def window_at(src, seg, start):
    """Index after a contiguous match of seg in src at or after start, allowing one uniform indent."""
    for i in range(start, len(src)-len(seg)+1):
        first=src[i]
        if not first.endswith(seg[0]): continue
        prefix=first[:len(first)-len(seg[0])]
        if prefix.strip(): continue
        if all((src[i+k]==prefix+line) or (not line and not src[i+k].strip()) for k,line in enumerate(seg)):
            return i+len(seg)
    return None
blocks=[(b.start(), b.group(1), b.group(2)) for b in re.finditer(r'<pre([^>]*)><code>(.*?)</code></pre>', html, re.S)]
if not blocks: fail("no code blocks")
sketches=0
for at,attrs,code in blocks:
    m=re.search(r'data-src="([^"]+)"', attrs)
    head=htmllib.unescape(code).split("\n")[0]
    if 'data-sketch' in attrs:
        if m: fail(f"block {head!r} is both a sketch and an excerpt"); continue
        if not in_impl(at): fail(f"sketch {head!r} outside implementation details"); continue
        if not re.search(r'<div class="code-window sketch"><div class="code-toolbar"><span></span><span></span><span></span><em>Sketch[^<]*</em></div>$', html[:at]):
            fail(f"sketch {head!r} is not labelled as a sketch")
        sketches+=1; continue
    if not m: fail(f"code block without data-src: {head!r}"); continue
    path=os.path.join(repo, m.group(1))
    if not os.path.isfile(path): fail(f"data-src file missing: {m.group(1)}"); continue
    src=open(path).read().split("\n")
    segs=[[]]
    for line in htmllib.unescape(code).split("\n"):
        if ELISION.match(line): segs.append([])
        else: segs[-1].append(line)
    pos=0
    for seg in segs:
        if not seg: fail(f"empty segment in block {head!r}"); break
        pos=window_at(src, seg, pos)
        if pos is None: fail(f"block {head!r} is not an excerpt of {m.group(1)}"); break
for pat in [r'DemoTask', r'DemoStatus', r'BundleStatus', r'TransactionSaga', r'\bTargets?\b', r'GetAllTargets', r'ReadThenWrite', r'\w*Demo(Album|Photo|Thumbnail|Slide)\w*', r'entities::(demo|examples)\b', r'entities/(demo|examples)/', r'feature *= *"(demo|examples)"', r'"(demo|examples)"\]', r'\bSlideshow\b', r'\bSlides?\b', r'FavoritesSaga', r'AddPhotoToFavorites']:
    if re.search(pat, html): fail(f"old example name {pat!r} in guide.html")
for pat in [r'\btasks?\b']:
    mm=re.search(pat, text, re.I)
    if mm: fail(f"old example domain {pat!r}: ...{text[max(0,mm.start()-40):mm.end()+40]!r}")
ID=re.compile(r'^([TACYRWNS][0-9]+|[0-9]+|Q[0-9]+|ROLE[0-9]+|SPAN[0-9]+|BACK[0-9]+)$')
have=re.findall(r'<(?:li|tr) data-rule="([^"]+)" data-mk="(built|partly|not|open)"', html)
if len(have)!=len(re.findall(r'data-rule=', html)): fail("a data-rule is not written as <li|tr data-rule=... data-mk=...>")
marker=dict(have)
have_ids=[r for r,_ in have]
for r in have_ids:
    if not ID.match(r): fail(f"page rule id {r!r} is not well formed")
for r in sorted(set(have_ids)):
    if have_ids.count(r)!=1: fail(f"rule {r} appears {have_ids.count(r)} times on the page")
# The page is the only list of rules. A rule that was in the last committed page and is gone now fails,
# unless it is named with --removed ID, so that removing a rule is deliberate.
import subprocess
allowed=set(sys.argv[i+1] for i,a in enumerate(sys.argv[:-1]) if a=='--removed')
rel=os.path.relpath(os.path.join(root, "content", "guide.html"), repo)
old=subprocess.run(["git","-C",repo,"show","HEAD:"+rel], capture_output=True, text=True)
if old.returncode==0:
    before=set(re.findall(r'<(?:li|tr) data-rule="([^"]+)"', old.stdout))
    for r in sorted(before-set(have_ids)-allowed): fail(f"rule {r} was on the committed page and is gone; pass --removed {r} if that is intended")
if '--rules' in sys.argv:
    for rid,title in re.findall(r'<(?:li|tr) data-rule="([^"]+)"[^>]*>(?:<td[^>]*>|<p class="p-claim"><span class="mk"></span>(?:<span[^>]*></span>)*<strong>)(.*?)(?:</strong>|</td>)', html, re.S):
        print(f"  {rid}\t{re.sub(r'<[^>]+>','',title).strip()}")
# A security rule is an S id, and the page marks it with data-security so its pill shows.
secure=set(re.findall(r'<li data-rule="([^"]+)" data-mk="[a-z]+" data-security>', html))
if len(secure)!=len(re.findall(r'data-security', html)): fail("a data-security is not written as <li data-rule=... data-mk=... data-security>")
for r in have_ids:
    if bool(re.match(r'^S[0-9]+$', r))!=(r in secure): fail(f"rule {r}: S ids and data-security must go together")
if 'li[data-security]' not in css: fail("no css for data-security")
for m in re.finditer(r'<(?:li|tr)( data-rule="[^"]+")? data-mk="open"', html):
    if not m.group(1): fail("an open capability has no data-rule id")
# Each rules.rs test names a site rule. Running tests pair with built or partly, ignored with not or partly.
TEST_RULE={'roles_today_the_cast_declares_labels':'ROLE1','roles_tv_keeps_nothing_and_cached_drops_only_once_archived':'ROLE4',
    'spans_returning_phone_asks_the_archive_for_older_history':'SPAN1',
    'come_back_step_1_saves_made_offline_arrive_on_reconnect':'BACK1',
    'come_back_colliding_save_becomes_a_question_not_a_change':'BACK4'}
tests_src=open(os.path.join(repo, "apps/photos/harness/tests/rules.rs")).read()
mismatches=[]
tests=re.findall(r'((?:#\[[^\]]*\]\s*)*)(?:async )?fn ((?:rule_[0-9]{2}|roles|spans|come_back)_\w+)', tests_src)
for attrs,name in tests:
    if name.startswith('rule_'): rid=str(int(name[5:7]))
    else: rid=TEST_RULE.get(name)
    if rid is None or rid not in marker: fail(f"rules.rs test {name} maps to no rule on the page"); continue
    # A test named `..._today_...` checks today's stand-in for a rule, not the rule, so it says nothing about the marker.
    if '_today_' in name: continue
    ignored='#[ignore' in attrs
    ok_marks={'not','partly'} if ignored else {'built','partly'}
    if marker[rid] not in ok_marks:
        mismatches.append(f"{name} is {'ignored' if ignored else 'running'} but {rid} is marked {marker[rid]}")
for mm in mismatches: print("MISMATCH", mm)
print("sketches:", sketches)
print("rules on page:", len(have_ids), "tests mapped:", len(tests), "mismatches:", len(mismatches))
print("OK" if ok else "FAILED"); sys.exit(0 if ok else 1)
