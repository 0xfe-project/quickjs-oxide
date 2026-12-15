// Closure-heavy calls: first create a batch of function values each capturing a different environment, then call them repeatedly in a loop.
// Covers: functions as values, captured variables, environment objects, indirect calls through function values, mutable captured variables.
function makeAdder(k: number): (x: number) => number {
  return (x: number) => x + k;
}

function makeCounter(start: number): () => number {
  let v = start;
  return () => {
    v = v + 1;
    return v;
  };
}

function makeAccum(scale: number): (a: number, b: number) => number {
  return (a: number, b: number) => a * scale + b;
}

const adders: ((x: number) => number)[] = [];
const counters: (() => number)[] = [];
const accums: ((a: number, b: number) => number)[] = [];
for (let i = 0; i < 128; i++) {
  adders.push(makeAdder(i));
  counters.push(makeCounter(i));
  accums.push(makeAccum(i + 1));
}

let sum = 0;
for (let r = 0; r < 30000000; r++) {
  const i = r % 128;
  sum += adders[i](r) + counters[i]() + accums[i](i, r);
}

console.log("closures", sum % 1000000007, sum);
