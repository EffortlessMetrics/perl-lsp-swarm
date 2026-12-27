import subprocess,json,threading,time,os,re,glob,random,sys,queue
class S:
    def __init__(s,bin,root,caps=None):
        s.p=subprocess.Popen([bin,'--stdio'],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=open(os.environ.get("ERR","/dev/null"),"ab"))
        s.n=0;s.resp={};s.order=[];s.dups=0;s.cv=threading.Condition();s.pause=threading.Event();s.pause.set();s.eof=False;s.t={}
        threading.Thread(target=s.rd,daemon=True).start()
        s.call('initialize',{'processId':None,'rootUri':'file://'+root,'workspaceFolders':[{'uri':'file://'+root,'name':'p'}],'capabilities':caps or {'textDocument':{'diagnostic':{}}}})
        s.note('initialized',{})
    def rd(s):
        o=s.p.stdout
        while True:
            s.pause.wait(); L=None
            while True:
                h=o.readline()
                if not h: 
                    with s.cv: s.eof=True; s.cv.notify_all()
                    return
                h=h.strip()
                if not h: break
                if h.lower().startswith(b'content-length'): L=int(h.split(b':')[1])
            m=json.loads(o.read(L))
            with s.cv:
                if 'method' in m:
                    if 'id' in m: s.send({'jsonrpc':'2.0','id':m['id'],'result':None})
                else:
                    if m['id'] in s.resp: s.dups+=1
                    s.resp[m['id']]=m; s.order.append(m['id']); s.t[m['id']]=time.time()
                s.cv.notify_all()
    def send(s,m):
        b=json.dumps(m).encode()
        s.p.stdin.write(b'Content-Length: %d\r\n\r\n'%len(b)+b); s.p.stdin.flush()
    def note(s,m,p): s.send({'jsonrpc':'2.0','method':m,'params':p})
    def req(s,m,p):
        s.n+=1; s.send({'jsonrpc':'2.0','id':s.n,'method':m,'params':p}); return s.n
    def wait(s,ids,to=60):
        e=time.time()+to
        with s.cv:
            while not all(i in s.resp for i in ids):
                r=e-time.time()
                if r<=0 or s.eof: return False
                s.cv.wait(r)
        return True
    def call(s,m,p,to=60):
        i=s.req(m,p)
        return s.resp[i] if s.wait([i],to) else 'TIMEOUT'
def files(root,k=12):
    f=sorted(glob.glob(root+'/lib/**/*.pm',recursive=True)); random.Random(5).shuffle(f); return f[:k]
def opn(s,fs):
    for f in fs: s.note('textDocument/didOpen',{'textDocument':{'uri':'file://'+f,'languageId':'perl','version':1,'text':open(f).read()}})
def poss(fs,n):
    P=[]
    for f in fs:
        for i,l in enumerate(open(f)):
            if l.startswith('=') or l.strip().startswith('#'): continue
            if l.startswith('__END__') or l.startswith('1;'): break
            for m in re.finditer(r'[A-Za-z_]\w{2,}',l): P.append((f,i,m.start()+1))
    random.Random(7).shuffle(P); return P[:n]
def settle(s):
    last=None;same=0
    for _ in range(60):
        r=json.dumps(s.call('workspace/symbol',{'query':'new'}).get('result')); same=same+1 if r==last and len(r)>5 else 0; last=r
        if same>=6: return
        time.sleep(1)
