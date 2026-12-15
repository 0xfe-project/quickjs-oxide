// Compact floating-point loop: Newton's method for square root (6 iterations per round), and another loop for the dot product of two arrays.
let acc = 0;
for (let i = 1; i <= 40000000; i++) {
  const x = i * 0.5;
  let v = x;
  for (let k = 0; k < 6; k++) {
    v = 0.5 * (v + x / v);
  }
  acc += v;
}

const a: number[] = [];
const b: number[] = [];
for (let i = 0; i < 1000000; i++) {
  a.push(i * 0.5 - 100);
  b.push(1 / (i + 1));
}
let dot = 0;
for (let r = 0; r < 10; r++) {
  for (let i = 0; i < a.length; i++) {
    dot += a[i] * b[i];
  }
}

console.log("acc", Math.floor(acc / 1000), "dot", Math.floor(dot * 1000));
