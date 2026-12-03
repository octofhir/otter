// A serialized dense prefix must yield to each observable element exactly once.
function make(n) { return {x:n, y:'v'}; }
for (let i=0;i<24;i++) JSON.stringify([make(i),make(i+1)]);
const rows=[make(0),make(1),make(2),make(3)];
const called = [];
rows[2].x = {toJSON(k){called.push(k); rows[3].y='late'; return 9;}};
const expected='[{"x":0,"y":"v"},{"x":1,"y":"v"},{"x":9,"y":"v"},{"x":3,"y":"late"}]';
if(JSON.stringify(rows)!==expected || called.join()!=='x') throw Error('late mutation');
const holes = [make(1),,make(3)];
const proto=Object.create(Array.prototype);
Object.defineProperty(proto,'1',{get(){called.push('index');return make(7);}});
Object.setPrototypeOf(holes,proto);
if(JSON.stringify(holes)!=='[{"x":1,"y":"v"},{"x":7,"y":"v"},{"x":3,"y":"v"}]') throw Error('hole');
const parent=make(0); const link=[make(0),{toJSON(){parent.x=9; return parent;}}]; parent.x=link;
let cyclic=false;
try {JSON.stringify(parent);} catch(e){cyclic=e instanceof TypeError;}
if(!cyclic || called.join()!=='x,index') throw Error('cycle');
console.log(called.join(),cyclic);
