# Shared tables. Header is name:type, with n = number, c = text, b = boolean. Column `fold` holds 0..4; the last column is the label.
import numpy as np, pandas as pd, json
from sklearn.datasets import load_digits, make_classification, load_breast_cancer
D='/work/native-ml/data/'; S='/work/native-ml/src/ydf/yggdrasil_decision_forests/test_data/dataset/'
def write(df, types, name, seed=7):
    f=np.random.default_rng(seed).permutation(len(df))%5
    df=df.copy(); lab=df.columns[-1]; df.insert(len(df.columns)-1,'fold',f); types={**types,'fold':'n'}
    df.columns=[f'{c}:{types[c]}' for c in df.columns]; df.to_csv(D+name+'.csv',index=False)
a=pd.read_csv(S+'adult_train.csv').sample(6000,random_state=1).reset_index(drop=True)
a['from_us']=(a.native_country=='United-States'); a['age']=a.age.astype(float); a.loc[a.index%37==0,'age']=np.nan
lab=a.pop('income'); a['income']=lab
write(a,{c:('b' if a[c].dtype==bool else 'n' if a[c].dtype.kind in 'if' else 'c') for c in a.columns},'adult')
b=pd.read_csv(S+'abalone.csv'); write(b,{c:('n' if b[c].dtype.kind in 'if' else 'c') for c in b.columns},'abalone')
def num(X,y,name):
    X=(X-X.mean(0))/np.where(X.std(0)==0,1,X.std(0)); d=pd.DataFrame(X,columns=[f'x{i}' for i in range(X.shape[1])]); d['y']=[f'c{v}' for v in y]
    write(d,{**{c:'n' for c in d.columns},'y':'c'},name)
num(*load_digits(return_X_y=True),'digits'); num(*load_breast_cancer(return_X_y=True),'cancer')
num(*make_classification(6000,10,n_informative=6,n_classes=3,class_sep=.8,random_state=3),'three')
r=np.random.default_rng(5); C=np.array([[0,0,0],[4,4,0],[0,5,5],[6,0,5]]); lab=r.integers(0,4,4000)
num(C[lab]+r.normal(size=(4000,3))*np.array([[.6],[1],[1.2],[.8]])[lab],lab,'blobs')
from statsforecast.utils import AirPassengersDF as ap
ts=pd.DataFrame({'ds':(ap.ds.dt.to_period('M').dt.to_timestamp().astype('datetime64[s]').astype('int64')),'y':ap.y}); ts.to_csv(D+'air.csv',index=False)
n=900; t=np.arange(n); d=pd.date_range('2021-01-01',periods=n)
y=50+.05*t-.09*np.clip(t-500,0,None)+6*np.sin(2*np.pi*t/7)+10*np.cos(2*np.pi*t/365.25)+r.normal(size=n)*2
pd.DataFrame({'ds':d.astype('datetime64[s]').astype('int64'),'y':y}).to_csv(D+'daily.csv',index=False)
