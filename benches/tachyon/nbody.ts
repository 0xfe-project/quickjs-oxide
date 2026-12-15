// n-body simulation: 40 particles; each time step computes the pairwise gravitational acceleration (a softening parameter avoids singularities),
// then advances position and velocity with symplectic Euler. Pure floating-point intensive computation; finally print the total energy (converted to integer).
interface Body {
  x: number;
  y: number;
  z: number;
  vx: number;
  vy: number;
  vz: number;
  mass: number;
}

const NB = 40;
const STEPS = 40000;
const DT = 0.001;
const SOFT = 0.01;
const G = 1.0;

const bodies: Body[] = [];
let seed = 42;
function rnd(): number {
  seed = (seed * 48271) % 2147483647;
  return seed / 2147483647;
}

for (let i = 0; i < NB; i++) {
  const b: Body = {
    x: rnd() * 2 - 1,
    y: rnd() * 2 - 1,
    z: rnd() * 2 - 1,
    vx: (rnd() - 0.5) * 0.1,
    vy: (rnd() - 0.5) * 0.1,
    vz: (rnd() - 0.5) * 0.1,
    mass: 0.5 + rnd(),
  };
  bodies.push(b);
}

// Acceleration buffer reused across steps to avoid allocating every step
const ax: number[] = [];
const ay: number[] = [];
const az: number[] = [];
for (let i = 0; i < NB; i++) {
  ax.push(0);
  ay.push(0);
  az.push(0);
}

for (let s = 0; s < STEPS; s++) {
  for (let i = 0; i < NB; i++) {
    const bi = bodies[i];
    let sx = 0;
    let sy = 0;
    let sz = 0;
    for (let j = 0; j < NB; j++) {
      if (i !== j) {
        const bj = bodies[j];
        const dx = bj.x - bi.x;
        const dy = bj.y - bi.y;
        const dz = bj.z - bi.z;
        const d2 = dx * dx + dy * dy + dz * dz + SOFT;
        const inv = 1 / (d2 * Math.sqrt(d2));
        sx += dx * inv * bj.mass;
        sy += dy * inv * bj.mass;
        sz += dz * inv * bj.mass;
      }
    }
    ax[i] = sx * G;
    ay[i] = sy * G;
    az[i] = sz * G;
  }
  for (let i = 0; i < NB; i++) {
    const b = bodies[i];
    b.vx = b.vx + ax[i] * DT;
    b.vy = b.vy + ay[i] * DT;
    b.vz = b.vz + az[i] * DT;
    b.x = b.x + b.vx * DT;
    b.y = b.y + b.vy * DT;
    b.z = b.z + b.vz * DT;
  }
}

let ke = 0;
let pe = 0;
for (let i = 0; i < NB; i++) {
  const b = bodies[i];
  ke += 0.5 * b.mass * (b.vx * b.vx + b.vy * b.vy + b.vz * b.vz);
  for (let j = i + 1; j < NB; j++) {
    const c = bodies[j];
    const dx = c.x - b.x;
    const dy = c.y - b.y;
    const dz = c.z - b.z;
    const d = Math.sqrt(dx * dx + dy * dy + dz * dz + SOFT);
    pe -= (b.mass * c.mass) / d;
  }
}

const energy = ke + pe;
console.log("nbody", Math.floor(energy * 1000000), Math.floor(ke * 1000000), Math.floor(pe * 1000000), NB, STEPS);
