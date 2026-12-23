# cmp.py DIR: compare the probe's output in DIR with the Python references.
import sys, os, numpy as np, pandas as pd
W='/work/native-ml/'; D=sys.argv[1]
from sklearn.metrics import adjusted_rand_score as ari
rd=lambda p: np.loadtxt(p,delimiter=',',ndmin=2)
def lab(n): d=pd.read_csv(W+f'data/{n}.csv',keep_default_na=False,dtype=str); v=d.iloc[:,-1]; return v if not d.columns[-1].endswith(':n') else v.astype(float)
def acc(P,y): return (np.array(sorted(set(y)))[P.argmax(1)]==y.values).mean()
def ll(P,y): c={v:i for i,v in enumerate(sorted(set(y)))}; q=P/P.sum(1,keepdims=True); return -np.log(np.clip(q[np.arange(len(y)),[c[v] for v in y]],1e-15,1)).mean()
print(f'{"run":26}{"max |diff|":>12}{"same class":>12}{"native":>10}{"python":>10}   (accuracy, or MAE)  logloss native/python')
for f in sorted(os.listdir(D)):
    if not f.endswith('.csv'): continue
    tool,n=f[:-4].rsplit('_',1); P=rd(D+'/'+f); r={'softmax-mlpack':'softmax','softmax-linfa':'softmax','svm-linfa':'svm','kmeans-mlpack':'kmeans','kmeans-linfa':'kmeans','gmm-mlpack':'gmm','gmm-linfa':'gmm'}.get(tool,'svm' if tool.startswith('svm') else tool)
    if not os.path.exists(W+f'ref/{r}_{n}.csv'): continue
    R=rd(W+f'ref/{r}_{n}.csv')
    if tool=='prophet':
        y=pd.read_csv(W+f'data/{n}.csv').y.values[-len(P):]; s=np.ptp(pd.read_csv(W+f'data/{n}.csv').y); m=lambda Q:np.abs(Q[:,0]-y).mean(); print(f'{f[:-4]:26}{np.abs(P[:,0]-R[:,0]).max():12.4g}{"":12}{m(P):10.4f}{m(R):10.4f}   yhat diff {np.abs(P[:,0]-R[:,0]).max()/s:.3%} of range; interval width {np.mean(P[:,2]-P[:,1]):.2f} vs {np.mean(R[:,2]-R[:,1]):.2f}'); continue
    y=lab(n)
    if r in('kmeans','gmm'): a=P[:,0] if P.shape[1]==1 else P.argmax(1); b=R[:,0] if R.shape[1]==1 else R.argmax(1); print(f'{f[:-4]:26}{"":12}{"":12}{ari(y,a):10.4f}{ari(y,b):10.4f}   (adjusted Rand against the truth) ARI between them {ari(a,b):.4f}'); continue
    if P.shape[1]==1: print(f'{f[:-4]:26}{np.abs(P-R).max():12.3g}{"":12}{np.abs(P[:,0]-y).mean():10.4f}{np.abs(R[:,0]-y).mean():10.4f}'); continue
    L='' if r=='svm' and tool!='svm-linfa' else f'   {ll(P,y):.4f}/{ll(R,y):.4f}' if r!='svm' else f'   {ll(P,y):.4f}/-'
    d=np.abs(P-R).max() if r!='svm' else np.nan
    print(f'{f[:-4]:26}{d:12.3g}{(P.argmax(1)==R.argmax(1)).mean():12.4f}{acc(P,y):10.4f}{acc(R,y):10.4f}{L}')
