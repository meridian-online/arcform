import numpy as np, warnings; warnings.filterwarnings('ignore')
exec(open('/work/native-ml/ref.py').read().split("if what=='ydf'")[0].replace('sys.argv[1]','""'))
from sklearn.linear_model import LogisticRegression; from sklearn.svm import LinearSVC
from sklearn.preprocessing import StandardScaler
rd=lambda p: np.loadtxt(W+p,delimiter=',',ndmin=2); acc=lambda P,y:(np.array(sorted(set(y)))[P.argmax(1)]==y).mean()
for n in ('big','bigraw'):
    t,f,k=load(n); X=t.iloc[:,:-1].values; y=t.iloc[:,-1].values; te=f==0
    a=LogisticRegression(C=1/(1e-4*(~te).sum()),max_iter=1000).fit(X[~te],y[~te]).score(X[te],y[te])
    s=LinearSVC(C=1/(1e-4*(~te).sum()),loss='hinge',max_iter=2000).fit(X[~te],y[~te]).score(X[te],y[te])
    print(n,'sklearn fold 0: softmax',a,'svm',s,'| native:',{m:round(acc(rd(f'run/lin/{m}_{n}.csv'),y),4) for m in ('softmax-mlpack','softmax-linfa','svm-mlpack0','svm-mlpack1','svm-mlpack2')},flush=True)
for l in (.01,.1):
    for n in ('cancer','digits'):
        t,f,k=load(n); X=t.iloc[:,:-1].values; y=t.iloc[:,-1].values; R=np.zeros((len(t),len(set(y)))); V=R.copy()
        for i in range(5):
            tr=f!=i; C=1/(l*tr.sum()); R[~tr]=LogisticRegression(C=C,max_iter=5000,tol=1e-8).fit(X[tr],y[tr]).predict_proba(X[~tr]); q=LinearSVC(C=C,loss='hinge',max_iter=50000).fit(X[tr],y[tr]).decision_function(X[~tr]); V[~tr]=q if q.ndim>1 else np.c_[-q,q]
        print(l,n,{m:(float(np.abs(rd(f'run/lin/{m}{l}_{n}.csv')-R).max().round(6)),round(acc(rd(f'run/lin/{m}{l}_{n}.csv'),y),4)) for m in('softmax-mlpack','softmax-linfa')},'sk',round(acc(R,y),4),'svm',round(acc(rd(f'run/lin/svm-mlpack0{l}_{n}.csv'),y),4),'sk',round(acc(V,y),4),flush=True)
