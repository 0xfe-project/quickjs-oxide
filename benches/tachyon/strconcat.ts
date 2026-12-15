// String concatenation and number-to-string conversion:
//   A. Build and discard: concatenate numbers into "item<number>," and keep appending, settling and restarting once a certain length is reached;
//   B. Individual number-to-string conversion, taking the length and the last character code;
//   C. join of a string array.
let sumA = 0;
let s = "";
let piece = 0;
for (let i = 0; i < 30000; i++) {
  s = s + "item" + i + ",";
  piece++;
  if (piece === 1000) {
    sumA = (sumA + s.length) % 1000000007;
    s = "";
    piece = 0;
  }
}
sumA = (sumA + s.length) % 1000000007;

let sumB = 0;
for (let i = 0; i < 12000000; i++) {
  const t = ((i * 7919) % 1000000) + "";
  sumB = (sumB + t.length + t.charCodeAt(t.length - 1)) % 1000000007;
}

const parts: string[] = [];
for (let i = 0; i < 5000; i++) {
  parts.push("k" + i);
}
const joined = parts.join("-");

console.log("strconcat", sumA, sumB, joined.length, joined.charCodeAt(0), joined.charCodeAt(joined.length - 1), parts.length);
