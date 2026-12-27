# Throwaway probe, never merged: how does the server treat other spellings of one file?
import os, sys, tempfile, time, urllib.request, zipfile
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from uri_probe_lsp import S
WIN = os.name == 'nt'
D = {'lib/Lib.pm': "package Lib;\nsub foo { 1 }\n1;\n", 'caller.pl': "use lib 'lib';\nuse Lib;\nLib::foo();\nLib::bar();\n"}
EDIT = "package Lib;\n\n\n\nsub bar { 1 }\n1;\n"
base = os.path.realpath(tempfile.mkdtemp())
bins = {'new': os.environ['PERL_LSP_BIN']}
if WIN and os.environ.get('V17_URL'):
    z = os.path.join(base, 'v17.zip'); urllib.request.urlretrieve(os.environ['V17_URL'], z)
    zipfile.ZipFile(z).extractall(os.path.join(base, 'v17'))
    bins['v0.17.0'] = next(os.path.join(p, f) for p, _, fs in os.walk(os.path.join(base, 'v17')) for f in fs if f in ('perllsp.exe', 'perl-lsp.exe'))
print('base', base, bins)
def spellings(root):
    if not WIN: return [root, root.replace('+', '%2B')]
    d, rest = root[0], root[2:].replace('\\', '/')
    return ['/%s:%s' % (d.upper(), rest), '/%s:%s' % (d.lower(), rest), '/%s%%3A%s' % (d.lower(), rest), '/%s%%3A%s' % (d.upper(), rest)]
n = 0
for b, exe in bins.items():
    for i in range(4 if WIN else 2):
        n += 1; root = os.path.join(base, 'p%d' % n if WIN else 'p+%d' % n); os.makedirs(os.path.join(root, 'lib'))
        for f, t in D.items(): open(os.path.join(root, f), 'w', newline='').write(t)
        enc = spellings(root)[i]; pre = 'file://' + enc + '/'
        s = S(exe, enc)
        doc = lambda f: {'textDocument': {'uri': pre + f}}
        def res(m, p):
            r = s.call(m, p)
            return r if r == 'TIMEOUT' else (r.get('result') or r.get('error') or [])
        loc = lambda r: sorted('%s:%d' % (x.get('uri', x.get('targetUri')), x.get('range', x.get('targetRange'))['start']['line']) for x in r) if isinstance(r, list) else r
        sym = lambda q: sorted('%s %s:%d' % (x['name'], x['location']['uri'], x['location']['range']['start']['line']) for x in res('workspace/symbol', {'query': q}))
        at = lambda l: dict(doc('caller.pl'), position={'line': l, 'character': 6}, context={'includeDeclaration': True})
        time.sleep(4); print('\n##', b, pre); print('  symbols foo, nothing open:', sym('foo'))
        for f in D: s.note('textDocument/didOpen', {'textDocument': dict(doc(f)['textDocument'], languageId='perl', version=1, text=D[f])})
        time.sleep(4)
        print('  symbols foo, open       :', sym('foo')); print('  references foo          :', loc(res('textDocument/references', at(2)))); print('  definition foo          :', loc(res('textDocument/definition', at(2))))
        s.note('textDocument/didChange', {'textDocument': dict(doc('lib/Lib.pm')['textDocument'], version=2), 'contentChanges': [{'text': EDIT}]}); time.sleep(3)
        print('  AFTER unsaved edit, foo -> bar on line 4')
        print('  symbols foo (want none) :', sym('foo')); print('  symbols bar             :', sym('bar'))
        print('  definition foo (want none):', loc(res('textDocument/definition', at(2)))); print('  definition bar          :', loc(res('textDocument/definition', at(3)))); print('  references bar          :', loc(res('textDocument/references', at(3))))
        s.p.kill()
sys.stdout.flush()
