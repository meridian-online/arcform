# Tables like the earlier test may have used: 50,000 x 10, a linear rule decides the class.
import numpy as np, pandas as pd; r=np.random.default_rng(2); W='/work/native-ml/data/'; n=50000
U=r.uniform(size=(n,10)); N=r.normal(size=(n,10)); w=r.normal(size=(10,3)); w2=r.normal(size=10)
S=np.r_[[100,.01],10.**r.uniform(-2,3,8)]
for name,X,y in (('u3',U,(U@w).argmax(1)),('n3',N,(N@w).argmax(1)),('u2',U,(U@w2>np.median(U@w2)).astype(int)),('n3wide',N*S,(N@w).argmax(1)),('u3shift',U*10+50,(U@w).argmax(1))):
    d=pd.DataFrame(X,columns=[f'x{i}:n' for i in range(10)]); d['fold:n']=r.permutation(n)%5; d['y:c']=[f'c{v}' for v in y]; d.to_csv(W+name+'.csv',index=False)
