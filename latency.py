import subprocess, sys, json, time, statistics as st, threading
def q(x): x=sorted(x); return "median %.1f  p95 %.1f  max %.1f ms"%(st.median(x), x[int(len(x)*.95)], x[-1])
d=[]
for _ in range(200):
    t=time.perf_counter(); time.sleep(0.005); d.append((time.perf_counter()-t)*1e3)
print("sleep(5ms):", q(d))
SRC="package Foo;\nuse strict;\nsub bar { my ($self)=@_; return 1 }\nmy $v = 1;\nbar();\n"
for exe in sys.argv[1:]:
    p=subprocess.Popen([exe,"--stdio"],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL)
    def send(m):
        b=json.dumps(dict(m,jsonrpc="2.0")).encode(); p.stdin.write(b"Content-Length: %d\r\n\r\n"%len(b)+b); p.stdin.flush()
    def recv():
        n=0
        while True:
            l=p.stdout.readline().strip()
            if not l: break
            if l.lower().startswith(b"content-length"): n=int(l.split(b":")[1])
        return json.loads(p.stdout.read(n))
    def ask(i,m,a):
        send({"id":i,"method":m,"params":a})
        while True:
            r=recv()
            if r.get("id")==i and "method" not in r: return r
            if "method" in r and "id" in r: send({"id":r["id"],"result":None})
    ask(1,"initialize",{"processId":None,"rootUri":None,"capabilities":{}}); send({"method":"initialized","params":{}})
    send({"method":"textDocument/didOpen","params":{"textDocument":{"uri":"file:///a.pl","languageId":"perl","version":1,"text":SRC}}})
    time.sleep(1); o=[]
    for i in range(200):
        t=time.perf_counter(); r=ask(100+i,"textDocument/hover",{"textDocument":{"uri":"file:///a.pl"},"position":{"line":4,"character":1}}); o.append((time.perf_counter()-t)*1e3); time.sleep(0.03)
    print(exe, "hover:", q(o)); p.kill()
