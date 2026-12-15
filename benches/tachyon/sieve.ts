// Sieve for primes: a boolean array filters out composites, then count the primes and sum them (all integers, easy to verify).
const N = 15000000;

const comp: boolean[] = [];
for (let i = 0; i < N; i++) comp.push(false);

let count = 0;
let sum = 0;
for (let i = 2; i < N; i++) {
  if (!comp[i]) {
    count++;
    sum = (sum + i) % 1000000007;
    for (let j = i * 2; j < N; j += i) {
      comp[j] = true;
    }
  }
}

// Then spot-check a few positions to make sure the array contents were really written
let spot = 0;
for (let i = N - 1000; i < N; i++) {
  if (comp[i]) spot++;
}

console.log("sieve", count, sum, N, spot);
