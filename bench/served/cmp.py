import json,sys
a=json.load(open('postgres.answers'))
def same(x,y):
    if isinstance(x,float) and isinstance(y,float): return abs(x-y)<=1e-4*max(1,abs(x))
    return x==y
for s in sys.argv[1:]:
    b=json.load(open(s+'.answers')); bad=[]
    for n in a:
        x,y=a[n],b.get(n)
        if isinstance(x,str) or isinstance(y,(str,type(None))) or len(x)!=len(y) or not all(len(p)==len(q) and all(map(same,p,q)) for p,q in zip(x,y)): bad.append(n)
    print(s,'differs from postgres in',bad)
