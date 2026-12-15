// Compact integer loop: Lehmer random number generator x = x * 48271 % 2147483647, all intermediate values stay within 2^53,
// so all three sides can compute it exactly with integers. The second loop is pure add/subtract/multiply and modulo.
let x = 1;
let acc = 0;
for (let i = 0; i < 20000000; i++) {
  x = (x * 48271) % 2147483647;
  if (x % 2 === 0) acc++;
}

let s = 0;
for (let i = 0; i < 20000000; i++) {
  s = (s + i * 3 + 7) % 999983;
}

console.log("acc", acc, "s", s, "x", x);
