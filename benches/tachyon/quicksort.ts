// Sorting: extract the sort keys from the object array and run a hand-written iterative quicksort on a number array
//(median-of-three + explicit stack, to avoid recursion-depth problems), then verify the order and compute a checksum.
interface Item {
  id: number;
  key: number;
}

const N = 800000;
const items: Item[] = [];
let seed = 12345;
for (let i = 0; i < N; i++) {
  seed = (seed * 48271) % 2147483647;
  items.push({ id: i, key: seed % 1000000 });
}

// Pre-sort processing: extract the keys into a separate array (a common practice in real programs)
const keys: number[] = [];
const ids: number[] = [];
for (let i = 0; i < N; i++) {
  keys.push(items[i].key);
  ids.push(items[i].id);
}

// Iterative quicksort: the stack holds [lo, hi] pairs (tsn does not support pop yet, so a fixed-size array + top index is used)
const stack: number[] = [];
for (let k = 0; k < 4096; k++) stack.push(0);
let top = 0;
stack[top] = 0;
top++;
stack[top] = N - 1;
top++;
while (top > 0) {
  top--;
  const hi = stack[top];
  top--;
  const lo = stack[top];
  if (lo >= hi) continue;
  let i = lo;
  let j = hi;
  const mid = Math.floor((lo + hi) / 2);
  const a = keys[lo];
  const b = keys[mid];
  const c = keys[hi];
  let pivot = a;
  if ((a <= b && b <= c) || (c <= b && b <= a)) pivot = b;
  else if ((b <= a && a <= c) || (c <= a && a <= b)) pivot = a;
  else pivot = c;
  while (i <= j) {
    while (keys[i] < pivot) i++;
    while (keys[j] > pivot) j--;
    if (i <= j) {
      const tk = keys[i];
      keys[i] = keys[j];
      keys[j] = tk;
      const ti = ids[i];
      ids[i] = ids[j];
      ids[j] = ti;
      i++;
      j--;
    }
  }
  if (lo < j) {
    stack[top] = lo;
    top++;
    stack[top] = j;
    top++;
  }
  if (i < hi) {
    stack[top] = i;
    top++;
    stack[top] = hi;
    top++;
  }
}

let sorted = true;
let checksum = 0;
for (let i = 1; i < N; i++) {
  if (keys[i] < keys[i - 1]) sorted = false;
}
for (let i = 0; i < N; i++) {
  checksum = (checksum + keys[i] * ((i % 97) + 1)) % 1000000007;
}
console.log("quicksort", sorted, keys[0], keys[N - 1], checksum, ids.length);
