# Models crossing between the native library and the Python packages.
import sys, numpy as np, pandas as pd, pyarrow as pa, ydf, lightgbm as lgb; ydf.verbose(0); D=sys.argv[1]; W='/work/native-ml/'
sys.argv=['x','none']; exec(open(W+'ref.py').read().split("if what=='ydf'")[0])
for L,n in (('gbt','adult'),('rf','adult'),('cart','adult'),('gbt','abalone'),('gbt','three')):
    t,f,k=load(n); S=t[f==0].iloc[:,:-1]; m=ydf.load_model(f'{D}/ydf-{L}_{n}.csv.model'); p=m.predict(pa.Table.from_pandas(S,preserve_index=False)); p=p.astype(float)
    P=np.loadtxt(f'{D}/ydf-{L}_{n}.csv',delimiter=',',ndmin=2)[f==0]; q=P[:,1] if P.shape[1]==2 else P[:,0] if P.shape[1]==1 else P
    print('native model read by Python ydf',L,n,'max diff',np.abs(p-q).max())
