// Optional numeric fields of object types (objfields.rs) next to classes with a numeric field of the same name (objclash.rs):
// only the object types a class instance can reach (assignable, weak type, assertion, chains) lose their integer range.
type State = { i?: number; l: number };          // ArrayLike is not assignable (needs l): stays an integer field
type Weak = { i?: number };                      // weak type: any class with i is assignable
type Both = { i?: number; n: number };           // Pair is assignable
type Tagged = { i?: number; z: number; q: string }; // reached only by an assertion (Odd2 lacks q)
type Chain = { i?: number };                     // reached through Weak (Weak is assignable to Chain)

class ArrayLike { i: number = 0; items: number[] = [1, 2, 3]; next(): number { return this.items[this.i++] ?? -1; } }
class Pair { i = 0.5; n = 2; }
class Odd { i = 2.25; k = 1; }
class Odd2 { i = 2.25; z = 3; }

function run(st: State, n: number): number {
  let i = st.i || 0, acc = 0;
  for (; i < n; ++i) acc += i & 7;
  st.i = i;
  return acc;
}
function weak(w: Weak): number { return (w.i || 0) * 2; }
function both(b: Both): number { return (b.i || 0) + b.n; }
function tagged(t: Tagged): number { return (t.i || 0) + t.z; }
function chain(c: Chain): number { return (c.i || 0) / 4; }

const st: State = { l: 0 };
console.log(run(st, 1000), run(st, 2000), st.i);
const al = new ArrayLike();
console.log(al.next(), al.next(), al.i);
const w1: Weak = { i: 3 };
const w2: Weak = new Odd();
console.log(weak(w1), weak(w2));
const b1: Both = { i: 4, n: 1 };
console.log(both(b1), both(new Pair()));
const t1: Tagged = { i: 5, z: 1, q: '' };
console.log(tagged(t1));
// The assertion only has to be compiled (Tagged then loses its range); converting a class instance to an object type that has a
// field the class lacks is not supported by tsn, so it is never executed
if (Date.now() < 0) console.log(tagged(new Odd2() as unknown as Tagged));
const c1: Chain = { i: 8 };

console.log(chain(c1));
