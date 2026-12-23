import sys, ctypes as C, numpy as np, re, pandas as pd
order=sys.argv[1] if len(sys.argv)>1 else 'label-first'
exec(open('/work/native-ml/ref.py').read().split("if what=='ydf'")[0].replace('sys.argv[1]','""'))
L=C.CDLL(W+'out/libydfc.dylib'); P=C.c_void_p; e=C.create_string_buffer(1024); S=C.c_size_t
for f in ('ydf_data_new','ydf_data_for_model','ydf_train'): getattr(L,f).restype=P
def arr(v): return (C.c_char_p*len(v))(*[s.encode() for s in v])
def fill(d,t,k,cols,lab,cl):
    for c in cols:
        n=c.encode(); v=t[c]
        if k[c]=='n': a=v.values.astype(np.float32); r=L.ydf_add_number(P(d),n,a.ctypes.data_as(P),S(len(a)),e,S(1024))
        elif k[c]=='b': a=v.values.astype(np.uint8); r=L.ydf_add_bool(P(d),n,a.ctypes.data_as(P),S(len(a)),e,S(1024))
        else: r=L.ydf_add_text(P(d),n,arr(v),S(len(v)),arr(cl) if c==lab else None,S(len(cl) if c==lab else 0),e,S(1024))
        assert r==0,e.value
for n in ('adult','abalone','digits','three'):
    t,f,k=load(n); lab=t.columns[-1]; reg=k[lab]=='n'; cl=[] if reg else sorted(set(t[lab])); feats=list(t.columns[:-1])
    for l,nm in (('gbt','GRADIENT_BOOSTED_TREES'),('cart','CART'),('rf','RANDOM_FOREST')):
        if n=='digits' and l!='cart' or l=='rf' and n!='abalone': continue
        R=np.loadtxt(W+f'ref/ydf-{l}_{n}.csv',delimiter=',',ndmin=2); m=[]
        for i in range(5):
            d=L.ydf_data_new(); fill(d,t[f!=i],k,[lab]+feats if order=='label-first' else feats+[lab],lab,cl)
            M=L.ydf_train(P(d),lab.encode(),int(reg),nm.encode(),0,C.c_int64(123456),e,S(1024)); assert M,e.value
            s=L.ydf_data_for_model(P(M)); fill(s,t[f==i],k,feats,lab,cl); K=L.ydf_outputs(P(M)); o=np.zeros((f==i).sum()*K,np.float32)
            assert L.ydf_predict(P(M),P(s),o.ctypes.data_as(P),S(len(o)),e,S(1024))==0,e.value
            q=o.reshape(-1,K).astype(float); q=np.c_[1-q,q] if len(cl)==2 else q; m.append(np.abs(q-R[f==i]).max())
        print(order,l,n,'max diff per fold',m,flush=True)
