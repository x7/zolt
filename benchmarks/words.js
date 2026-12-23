const counts = new Map();
for (let i = 0; i < 5000000; i++) {
  const word = `word${(i * 7919) % 100003}`;
  counts.set(word, (counts.get(word) ?? 0) + 1);
}
const words = [...counts.keys()];
words.sort();
console.log(counts.size, words[0], counts.get(words[0]) ?? 0);
