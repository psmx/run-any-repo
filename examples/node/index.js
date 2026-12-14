// A dependency-free report; the input travels with the repository.
const routes = require("./distances.json");
const byDistance = Object.entries(routes).sort((a, b) => b[1] - a[1]);
const total = byDistance.reduce((sum, [, distance]) => sum + distance, 0);
console.log("Run Any Repo • Node.js");
console.log(`${byDistance.length} routes, ${total} km in total.`);
console.log(`Longest route: ${byDistance[0][0]}.`);
