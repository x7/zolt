const limit = 20000000;
const composite = [];
for (let i = 0; i <= limit; i++) {
  composite.push(false);
}
let count = 0;
for (let i = 2; i <= limit; i++) {
  if (composite[i]) {
    continue;
  }
  count += 1;
  let multiple = i * i;
  while (multiple <= limit) {
    composite[multiple] = true;
    multiple += i;
  }
}
console.log(count);
