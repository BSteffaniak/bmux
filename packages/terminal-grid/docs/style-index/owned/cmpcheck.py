import sys,re
rows={}
for l in open(sys.argv[1]):
    if not l.strip(): continue
    p=l.split(); k,leg=p[0],p[1]
    dig=re.search(r'digest=(\w+)',l).group(1)
    a=re.search(r'(\d+) allocations / (\d+) requested bytes .*peak_live=(\d+)',l).groups()
    rows.setdefault(k,{})[leg]=(dig,a)
for k,v in rows.items():
    legs=list(v); c=v['control']; x=v[[l for l in legs if l!='control'][0]]
    print(f"{k:16} same={c[0]==x[0]} allocs {c[1][0]}->{x[1][0]} bytes {c[1][1]}->{x[1][1]} peak {c[1][2]}->{x[1][2]}")
