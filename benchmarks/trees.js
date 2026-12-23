class Node {
  constructor(left, right) {
    this.left = left;
    this.right = right;
  }
}

function build(depth) {
  if (depth === 0) {
    return new Node(null, null);
  }
  return new Node(build(depth - 1), build(depth - 1));
}

function count(node) {
  if (node !== null) {
    return 1 + count(node.left) + count(node.right);
  }
  return 0;
}

const keep = build(20);
let total = 0;
for (let i = 0; i < 200; i++) {
  total += count(build(16));
}
console.log(total, count(keep));
