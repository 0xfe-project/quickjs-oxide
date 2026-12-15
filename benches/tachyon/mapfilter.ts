// Filtering / aggregating / pre-sort processing of object arrays: a map/filter/reduce chain, plus grouping by department and summing,
// and generating sort keys then taking the max and min. The data is fixed pseudo-random, with the size hard-coded below.
interface Emp {
  id: number;
  dept: number;
  salary: number;
}

const N = 200000;
const emps: Emp[] = [];
for (let i = 0; i < N; i++) {
  emps.push({ id: i, dept: i % 12, salary: 30000 + ((i * 7919) % 70000) });
}

let r1 = 0;
let r2 = 0;
let r3 = 0;
let r4 = 0;
let r5 = 0;

for (let round = 0; round < 32; round++) {
  // filter -> map -> reduce: the sum of doubled salaries for high earners, and the count
  r1 += emps.filter((e: Emp) => e.salary >= 70000).map((e: Emp) => e.salary * 2).reduce((a: number, v: number) => a + v, 0);
  r2 += emps.filter((e: Emp) => e.dept === 3).length;

  // forEach grouping and summing (12 departments, using a fixed-length array as buckets)
  const sums: number[] = [];
  for (let d = 0; d < 12; d++) sums.push(0);
  emps.forEach((e: Emp) => {
    sums[e.dept] = sums[e.dept] + e.salary;
  });
  r3 += sums[round % 12];

  // Pre-sort processing: compute sort keys, scan once to get the max/min and the count of "key not increasing" occurrences
  const keys = emps.map((e: Emp) => e.salary * 1000 + e.id);
  let mx = keys[0];
  let mn = keys[0];
  let drops = 0;
  for (let i = 1; i < keys.length; i++) {
    if (keys[i] > mx) mx = keys[i];
    if (keys[i] < mn) mn = keys[i];
    if (keys[i] < keys[i - 1]) drops++;
  }
  r4 += (mx - mn) % 1000000007;
  r5 += drops;
}

// some / every / slice / concat / indexOf each once
const anyHigh = emps.some((e: Emp) => e.salary > 99900);
const allAbove = emps.every((e: Emp) => e.salary >= 30000);
const head = emps.slice(0, 1000);
const larger = head.concat(head);
// tsn's indexOf currently only supports number arrays and string arrays, so it searches over the id array.
const ids = larger.map((e: Emp) => e.id);
const idx = ids.indexOf(ids[17]);
console.log("mapfilter", r1 % 1000000007, r2, r3 % 1000000007, r4, r5, anyHigh, allAbove, larger.length, idx, emps.length);
