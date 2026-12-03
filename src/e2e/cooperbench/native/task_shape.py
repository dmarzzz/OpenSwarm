"""Touch density of a CooperBench task: the share of feature pairs whose reference patches change overlapping lines.

    PYTHONPATH=src/e2e/cooperbench/native python3.12 src/e2e/cooperbench/native/task_shape.py
"""
import mktasks, re, itertools, json, sys
out={}
for repo,task,name in [('pallets_click_task',2068,'click'),('pallets_jinja_task',1621,'jinja'),('samuelcolvin_dirty_equals_task',43,'dirty-equals'),('dspy_task',8563,'dspy a'),('dspy_task',8635,'dspy b')]:
    d=mktasks.DATASET/repo/f'task{task}'; R={}
    for f in sorted(d.glob('feature*'), key=lambda p:int(p.name[7:])):
        cur=None; spans=[]
        for line in (f/'feature.patch').read_text().splitlines():
            m=re.match(r'diff --git a/(\S+)',line)
            if m: cur=m[1]
            m=re.match(r'@@ -(\d+)(?:,(\d+))? ',line)
            if m and cur and not cur.startswith('tests'): a=int(m[1]); n=int(m[2] or 1); spans.append((cur,a,a+max(n,1)))
        R[int(f.name[7:])]=spans
    n=len(R); pairs=list(itertools.combinations(R,2))
    def touch(x,y): return any(f1==f2 and a1<b2 and a2<b1 for f1,a1,b1 in R[x] for f2,a2,b2 in R[y])
    E=[(x,y) for x,y in pairs if touch(x,y)]
    deg={k:sum(1 for e in E if k in e) for k in R}
    out[name]={'pieces':n,'touch_pairs':len(E),'pairs':len(pairs),'touch_density':round(len(E)/len(pairs),2),'max_degree':max(deg.values()),'min_degree':min(deg.values())}
print(json.dumps(out,indent=1))
