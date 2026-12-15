// Recursive function calls: naive tree-recursive fib (call count grows exponentially), plus one layer of mutual recursion.
// Covers: function call overhead, return, ternary expressions, boolean returns.
function fib(n: number): number {
  return n < 2 ? n : fib(n - 1) + fib(n - 2);
}

function isEven(n: number): boolean {
  return n === 0 ? true : isOdd(n - 1);
}

function isOdd(n: number): boolean {
  return n === 0 ? false : isEven(n - 1);
}

let sum = 0;
for (let i = 0; i < 200; i++) {
  sum += fib(27);
}
sum += fib(32);

let deep = 0;
for (let i = 0; i < 200; i++) {
  if (isEven(4000)) deep++;
}

console.log("fib", sum, "deep", deep);
