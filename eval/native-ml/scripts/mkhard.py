# 50,000 rows by 10 columns, three classes a linear model separates well, features left on their own scales and away from zero.
import numpy as np, pandas as pd; r=np.random.default_rng(1); W='/work/native-ml/data/'
n=50000; y=r.integers(0,3,n); C=r.normal(size=(3,10))*3; X=C[y]+r.normal(size=(n,10))
for name,Z in (('big',X),('bigraw',X*np.logspace(-1,2,10)+np.arange(10)*20)):
    d=pd.DataFrame(Z,columns=[f'x{i}:n' for i in range(10)]); d['fold:n']=r.permutation(n)%5; d['y:c']=[f'c{v}' for v in y]; d.to_csv(W+name+'.csv',index=False)
