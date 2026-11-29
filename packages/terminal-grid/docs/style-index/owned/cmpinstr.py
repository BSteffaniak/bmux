import sys,collections
d=collections.defaultdict(list); order=[]
for f in sys.argv[1:]:
  for l in open(f):
    k,leg,i,v=l.split(); d[(k,leg)].append(int(v))
    if k not in order: order.append(k)
legs=[]
for (_,leg) in d:
    if leg not in legs: legs.append(leg)
base='control'
print(f"{'workload':16}" + "".join(f"{l+' min M':>16}{'spread%':>9}" for l in legs) + "".join(f"{l+' Δ%':>12}" for l in legs if l!=base))
for k in order:
    row=f"{k:16}"
    for leg in legs:
        v=d[(k,leg)]; row+=f"{min(v)/1e6:16.2f}{(max(v)-min(v))/min(v)*100:9.2f}"
    c=min(d[(k,base)])
    for leg in legs:
        if leg!=base: row+=f"{(min(d[(k,leg)])-c)/c*100:+12.1f}"
    print(row)
