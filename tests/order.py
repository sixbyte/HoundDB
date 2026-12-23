"""Lines of different shapes, mixed: `find` must return them in the order in which they arrived."""
import random, subprocess, sys, tempfile
B = "target/release/hounddb"; d = tempfile.mkdtemp(); r = random.Random(1); n = 0
shapes = ['{{"user":"{u}","n":{i}}}', '{{"account":"{u}","path":"/a/{i}","ok":true}}', "{i} login {u} from 10.0.0.{k}", '<{k}> "{u}" [{i}]', "\x01{i}\t{u}\t\t"]
L = [r.choice(shapes).format(u=f"user{r.randrange(40)}", i=i, k=r.randrange(250)) for i in range(60000)]
open(f"{d}/in.log", "w").write("\n".join(L) + "\n")
subprocess.run([B, "ingest", f"{d}/in.log", f"{d}/s", "0.25"], check=True, capture_output=True)
for u in range(40):
    want = [l for l in L if f"user{u}" in l.replace('"', " ").replace("\t", " ").split() or f'"user{u}"' in l]
    got = subprocess.run([B, "find", f"{d}/s", f"user{u}"], capture_output=True, text=True, env={"SHOW": "1"}).stdout.split("\n")[1:-1]
    if got != want: print("ORDER", u, len(got), len(want), [x for x in want if x not in got][:3]); sys.exit(1)
    n += len(got)
print("order: OK,", n, "lines")
