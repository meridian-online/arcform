import sys, numpy as np, pandas as pd, pyarrow as pa, warnings, time; warnings.filterwarnings('ignore')
W='/work/native-ml/'; what=sys.argv[1]
def load(n):
    d=pd.read_csv(W+f'data/{n}.csv',keep_default_na=False,dtype=str); f=d.pop('fold:n').astype(int).values; t={}
    for c in d.columns:
        a,k=c.rsplit(':',1); v=d[c]; t[a]=pd.to_numeric(v.where(v!='',None)).astype(float) if k=='n' else (v=='True') if k=='b' else v
    return pd.DataFrame(t),f,{c.rsplit(':',1)[0]:c.rsplit(':',1)[1] for c in d.columns}
def save(name,P): np.savetxt(W+f'ref/{name}.csv',P,delimiter=',',fmt='%.17g')
if what=='ydf':
    import ydf; ydf.verbose(0)
    for n in ('adult','abalone','digits','three'):
        t,f,k=load(n); lab=t.columns[-1]; reg=k[lab]=='n'
        for L,c in (('gbt',ydf.GradientBoostedTreesLearner),('rf',ydf.RandomForestLearner),('cart',ydf.CartLearner)):
            if n in('digits',) and L!='cart' : continue
            s=time.time(); out=None; feats=[c for c in t.columns if c!=lab]
            for i in range(5):
                # as operators/ydf/ydf_forest.py calls it; text NULLs reach it as "" there too
                T=pa.Table.from_pandas(t[f!=i],preserve_index=False); S=pa.Table.from_pandas(t[f==i],preserve_index=False)
                m=c(label=lab,task=ydf.Task.REGRESSION if reg else ydf.Task.CLASSIFICATION,features=feats,random_seed=123456,num_threads=1).train(T.select(feats+[lab]),verbose=0)
                p=m.predict(S.select(feats)); p=p[:,None] if reg else np.c_[1-p.astype(float),p] if p.ndim==1 else p
                if out is None: out=np.zeros((len(t),p.shape[1])); m.save(W+f'ref/ydfmodel_{L}_{n}'); 
                out[f==i]=p
            save(f'ydf-{L}_{n}',out); print('ydf',L,n,round(time.time()-s,1),flush=True)
if what=='lgbm':
    import lightgbm as lgb
    for n in ('adult','abalone','digits','three'):
        t,f,k=load(n); lab=t.columns[-1]; X=np.empty((len(t),t.shape[1]-1)); cat=[]
        for j,c in enumerate(t.columns[:-1]):
            if k[c]=='c': u={v:i for i,v in enumerate(sorted(set(t[c])-{''}))}; X[:,j]=[u.get(v,np.nan) for v in t[c]]; cat.append(j)
            else: X[:,j]=t[c].astype(float)
        cl=sorted(set(t[lab])) if k[lab]=='c' else []; K=max(1,len(cl)); y=np.array([cl.index(v) for v in t[lab]]) if cl else t[lab].values
        p={'objective':'regression' if K==1 else 'binary' if K==2 else 'multiclass','seed':123456,'num_threads':1,'deterministic':True,'force_row_wise':True,'bagging_fraction':.8,'bagging_freq':1,'feature_fraction':.8,'verbosity':-1,**({'num_class':K} if K>2 else {})}
        out=np.zeros((len(t),K))
        for i in range(5):
            b=lgb.train(p,lgb.Dataset(X[f!=i],y[f!=i],categorical_feature=cat,params=p),100); q=b.predict(X[f==i],num_threads=1); out[f==i]=q[:,None] if K==1 else np.c_[1-q,q] if K==2 else q
            if i==0: b.save_model(W+f'ref/lgbm_{n}.txt')
        save(f'lgbm_{n}',out)
if what=='sk':
    from sklearn.linear_model import LogisticRegression; from sklearn.svm import LinearSVC; from sklearn.cluster import KMeans; from sklearn.mixture import GaussianMixture
    for n in ('digits','cancer','three'):
        t,f,k=load(n); X=t.iloc[:,:-1].values; y=t.iloc[:,-1].values; K=len(set(y)); a=np.zeros((len(t),K)); b=a.copy()
        for i in range(5):
            tr=f!=i; C=1/(1e-4*tr.sum())
            a[~tr]=LogisticRegression(C=C,max_iter=5000,tol=1e-6).fit(X[tr],y[tr]).predict_proba(X[~tr])
            q=LinearSVC(C=C,loss='hinge',max_iter=100000,tol=1e-3).fit(X[tr],y[tr]).decision_function(X[~tr]); b[~tr]=q if q.ndim>1 else np.c_[-q,q]
        save(f'softmax_{n}',a); save(f'svm_{n}',b)
    t,f,k=load('blobs'); X=t.iloc[:,:-1].values; save('kmeans_blobs',KMeans(4,n_init=5,random_state=0).fit(X).labels_[:,None].astype(float)); g=GaussianMixture(4,n_init=5,random_state=0).fit(X); save('gmm_blobs',g.predict_proba(X)); print('sklearn gmm mean loglik',g.score(X))
if what=='prophet':
    import logging; logging.getLogger('cmdstanpy').setLevel(50); from prophet import Prophet
    for n,h in (('air',12),('daily',90)):
        d=pd.read_csv(W+f'data/{n}.csv'); d['ds']=pd.to_datetime(d.ds,unit='s'); 
        for r in ('','_again'):
            np.random.seed(1); m=Prophet().fit(d[:-h],seed=1); p=m.predict(d[['ds']][-h:]); save(f'prophet_{n}{r}',p[['yhat','yhat_lower','yhat_upper']].values)
    from statsforecast import StatsForecast; from statsforecast.models import AutoARIMA,AutoETS,AutoTheta,SeasonalNaive
    for n,h,s in (('air',12,12),('daily',90,7)):
        d=pd.read_csv(W+f'data/{n}.csv'); d['ds']=pd.to_datetime(d.ds,unit='s'); d['unique_id']='a'
        q=StatsForecast([AutoETS(s),AutoTheta(s),SeasonalNaive(s)]+([AutoARIMA(season_length=s)]),freq='MS' if n=='air' else 'D').forecast(df=d[:-h],h=h)
        y=d.y[-h:].values; print(n,'statsforecast MAE',{c:round(float(np.abs(q[c].values-y).mean()),3) for c in q.columns if c not in('unique_id','ds')})
        P=np.loadtxt(W+f'ref/prophet_{n}.csv',delimiter=','); print(n,'python prophet MAE',np.abs(P[:,0]-y).mean())
