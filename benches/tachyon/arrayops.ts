// Lots of push and random read/write on arrays: first push 4 million numbers onto the tail (exercising growth),
// then use Lehmer random numbers as indices for 20 million reads and writes.
const a: number[] = [];
let seed = 1;
for (let i = 0; i < 4000000; i++) {
  seed = (seed * 48271) % 2147483647;
  a.push(seed % 1000);
}

const n = a.length;
let acc = 0;
let idx = 12345;
for (let i = 0; i < 20000000; i++) {
  idx = (idx * 48271) % n;
  const v = a[idx];
  acc += v;
  a[idx] = (v + 1) % 1000;
}

// then scan once sequentially (comparison: random access vs sequential access)
let seq = 0;
for (let i = 0; i < n; i++) {
  seq = (seq + a[i]) % 1000000007;
}

console.log("arrayops", acc % 1000000007, "seq", seq, "n", n, "head", a[0], "tail", a[n - 1]);
