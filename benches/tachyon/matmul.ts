// 2D arrays and matrix multiplication: multiply two NxN matrices, then sum the result.
// The matrices use number[][] (rows are separate arrays), matching the Node code; the Go side uses [][]float64.
const N = 800;

function makeMat(seed0: number): number[][] {
  const m: number[][] = [];
  let seed = seed0;
  for (let i = 0; i < N; i++) {
    const row: number[] = [];
    for (let j = 0; j < N; j++) {
      seed = (seed * 48271) % 2147483647;
      row.push((seed % 2000) / 1000 - 1);
    }
    m.push(row);
  }
  return m;
}

function mul(a: number[][], b: number[][]): number[][] {
  const c: number[][] = [];
  for (let i = 0; i < N; i++) {
    const row: number[] = [];
    for (let j = 0; j < N; j++) row.push(0);
    for (let j = 0; j < N; j++) {
      const aij = a[i][j];
      const bj = b[j];
      for (let k = 0; k < N; k++) {
        row[k] = row[k] + aij * bj[k];
      }
    }
    c.push(row);
  }
  return c;
}

const a = makeMat(12345);
const b = makeMat(6789);
const c = mul(a, b);

let sum = 0;
let diag = 0;
for (let i = 0; i < N; i++) {
  diag += c[i][i];
  for (let j = 0; j < N; j++) sum += c[i][j];
}

console.log("matmul", Math.floor(sum * 1000), Math.floor(diag * 1000), N);
