// Array-functional: chains of map / filter / reduce / flatMap / find / some /
// every / sort / includes / indexOf / join over arrays of records, with
// destructuring, spread and Object.entries / fromEntries, the shape of data
// transformation code in UI libraries; written for this harness.
(function () {
  const people = [];
  for (let i = 0; i < 5000; i++) {
    people.push({ id: i, name: 'person' + i, age: 18 + (i * 7) % 60, team: 'team' + (i % 12), tags: ['t' + (i % 5), 't' + (i % 9)] });
  }
  let total = 0;
  for (let round = 0; round < 25; round++) {
    const adults = people.filter(({ age }) => age >= 21 + (round % 5));
    const names = adults.map((p) => p.name.toUpperCase());
    total += names.join(',').length;
    const byTeam = adults.reduce((acc, p) => {
      (acc[p.team] || (acc[p.team] = [])).push(p);
      return acc;
    }, {});
    const stats = Object.fromEntries(
      Object.entries(byTeam).map(([team, list]) => [team, list.reduce((s, p) => s + p.age, 0) / list.length])
    );
    total += Math.round(Object.values(stats).reduce((a, b) => a + b, 0));
    const tags = people.flatMap((p) => p.tags);
    const unique = [...new Set(tags)].sort();
    total += unique.length + tags.indexOf('t4') + (tags.includes('t8') ? 1 : 0);
    const found = people.find((p) => p.age === 40 + round);
    total += found ? found.id : -1;
    total += people.some((p) => p.age > 76) ? 1 : 0;
    total += people.every((p) => p.age >= 18) ? 1 : 0;
    const sorted = adults.slice(0, 1500).sort((a, b) => a.age - b.age || a.id - b.id);
    total += sorted[700].id;
    const pairs = sorted.slice(0, 300).map((p, i, arr) => [p.id, arr[arr.length - 1 - i].id]);
    total += pairs.reduce((s, [a, b]) => s + (a ^ b), 0);
    const merged = people.slice(0, 500).map((p) => ({ ...p, score: p.age * 2, tags: [...p.tags, 'x'] }));
    total += merged.filter((p) => p.score > 100).length;
    total %= 1000000007;
  }
  return String(total);
})();
