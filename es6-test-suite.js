// ES6+ Features Test Suite for QuickJS Oxide
// All features should work correctly with OXC frontend

// 1. Arrow functions
const add = (a, b) => a + b;
print("1. Arrow functions:", add(1, 2) === 3 ? "PASS" : "FAIL");

// 2. Let/const
const x = 10;
let y = 20;
y = 30;
print("2. Let/const:", x === 10 && y === 30 ? "PASS" : "FAIL");

// 3. Template literals
const name = "World";
const greeting = `Hello, ${name}!`;
print("3. Template literals:", greeting === "Hello, World!" ? "PASS" : "FAIL");

// 4. Destructuring - Array
const [a, b] = [1, 2];
print("4. Destructuring (array):", a === 1 && b === 2 ? "PASS" : "FAIL");

// 5. Destructuring - Object
const {foo, bar} = {foo: 1, bar: 2};
print("5. Destructuring (object):", foo === 1 && bar === 2 ? "PASS" : "FAIL");

// 6. Default parameters
const withDefault = (x = 5) => x;
print("6. Default parameters:", withDefault() === 5 && withDefault(10) === 10 ? "PASS" : "FAIL");

// 7. Rest parameters
const sum = (...nums) => nums.reduce((a, b) => a + b, 0);
print("7. Rest parameters:", sum(1, 2, 3) === 6 ? "PASS" : "FAIL");

// 8. Spread in arrays
const arr1 = [1, 2];
const arr2 = [...arr1, 3, 4];
print("8. Spread in arrays:", arr2.length === 4 && arr2[2] === 3 ? "PASS" : "FAIL");

// 9. Spread in calls
const max = Math.max(...[1, 5, 3]);
print("9. Spread in calls:", max === 5 ? "PASS" : "FAIL");

// 10. Computed property names
const key = "dynamic";
const obj = {[key]: 42};
print("10. Computed property names:", obj.dynamic === 42 ? "PASS" : "FAIL");

// 11. Shorthand property assignment
const val = 99;
const obj2 = {val};
print("11. Shorthand properties:", obj2.val === 99 ? "PASS" : "FAIL");

// 12. for...of loops
const nums = [1, 2, 3];
let total = 0;
for (const n of nums) total += n;
print("12. for...of loops:", total === 6 ? "PASS" : "FAIL");

// 13. for...in loops
const dict = {a: 1, b: 2};
let keys = "";
for (const k in dict) keys += k;
print("13. for...in loops:", keys === "ab" ? "PASS" : "FAIL");

// 14. Classes
class Counter {
    constructor(n) {
        this.count = n;
    }
    increment() {
        return ++this.count;
    }
}
const counter = new Counter(0);
print("14. Classes:", counter.increment() === 1 ? "PASS" : "FAIL");

// 15. Optional chaining
const nested = {a: {b: 42}};
print("15. Optional chaining:", nested?.a?.b === 42 && nested?.x?.b === undefined ? "PASS" : "FAIL");

// 16. Try/catch/finally
let caught = false;
let finalized = false;
try {
    throw new Error("test");
} catch (e) {
    caught = true;
} finally {
    finalized = true;
}
print("16. Try/catch/finally:", caught && finalized ? "PASS" : "FAIL");

// 17. Delete operator
const obj3 = {x: 1, y: 2};
delete obj3.x;
print("17. Delete operator:", obj3.x === undefined && obj3.y === 2 ? "PASS" : "FAIL");

print("\nAll tests completed!");

