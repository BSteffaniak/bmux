import math,random,sys
W,H=1280,960
random.seed(7)
def grid(n):
    return [[random.random() for _ in range(n+2)] for _ in range(n+2)]
layers=[(grid(n),n,a) for n,a in((4,.5),(11,.25),(29,.13),(83,.07),(211,.05))]
def noise(x,y):
    t=0
    for g,n,a in layers:
        fx=x/W*n; fy=y/H*n; i=int(fx); j=int(fy); u=fx-i; v=fy-j
        u=u*u*(3-2*u); v=v*v*(3-2*v)
        t+=a*((g[j][i]*(1-u)+g[j][i+1]*u)*(1-v)+(g[j+1][i]*(1-u)+g[j+1][i+1]*u)*v)
    return t
out=bytearray()
for y in range(H):
    for x in range(W):
        n=noise(x,y); m=noise(W-1-x,(y*2)%H)
        horizon=0.45*H+80*math.sin(x/170)+40*n
        if y<horizon: c=(90+90*n+30*y/H,130+80*n,190+50*m)          # sky with clouds
        elif (x//90+y//70)%5==0: c=(60+140*m,50+60*n,40+50*n)         # hard-edged blocks
        else: c=(50+90*n,90+110*m,40+60*n)                            # foliage
        g=random.gauss(0,2.5)
        out+=bytes(max(0,min(255,int(v+g))) for v in c)
open('photo.ppm','wb').write(b'P6\n%d %d\n255\n'%(W,H)+out)
