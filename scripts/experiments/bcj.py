import sys,re,subprocess
d=bytearray(open(sys.argv[1],'rb').read())
n=len(d); i=0
pat=re.compile(rb'[\xe8\xe9]')
pos=0
while True:
    m=pat.search(d,pos)
    if not m: break
    i=m.start()
    if i+5>n: break
    b=d[i+4]
    if b in(0,255):
        rel=int.from_bytes(d[i+1:i+5],'little')
        a=(rel+i+5)&0xffffffff
        d[i+1:i+5]=a.to_bytes(4,'little')
        pos=i+5
    else: pos=i+1
open('/tmp/bcj.out','wb').write(d)
