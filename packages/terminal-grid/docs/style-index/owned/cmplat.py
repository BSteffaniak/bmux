import sys,collections,statistics as st
d=collections.defaultdict(list); order=[]
for l in open(sys.argv[1]):
    k,leg,i,p50,p99,mx=l.split(); d[(k,leg)].append((int(p50),int(p99),int(mx)))
    if k not in order: order.append(k)
legs=[]
for (_,leg) in d:
    if leg not in legs: legs.append(leg)
print(f"{'workload':16}"+"".join(f"{leg:>34}" for leg in legs))
print(f"{'':16}"+"".join(f"{'med p50 / med p99 / worst p99 / max µs':>34}" for leg in legs))
for k in order:
    row=f"{k:16}"
    for leg in legs:
        v=d[(k,leg)]
        row+=f"{st.median(x[0] for x in v)/1e3:9.1f}{st.median(x[1] for x in v)/1e3:9.1f}{max(x[1] for x in v)/1e3:8.1f}{max(x[2] for x in v)/1e3:8.1f}"
    print(row)
