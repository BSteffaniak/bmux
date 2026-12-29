// A small program with a question, a menu and a line with history, for `lines.drive`.
const readline = require("readline");
const { stdin, stdout } = process;
const ask = (question, history) => new Promise((answered) => {
  const rl = readline.createInterface({ input: stdin, output: stdout, history });
  rl.question(question, (answer) => { rl.close(); answered(answer); });
});
const choose = (choices) => new Promise((chosen) => {
  let at = 0;
  const draw = () => choices.forEach((one, i) => stdout.write(`${i === at ? ">" : " "} ${one}\n`));
  const pressed = (text, { name }) => {
    if (name === "return") {
      stdin.off("keypress", pressed);
      stdin.setRawMode(false).pause();
      chosen(choices[at]);
      return;
    }
    at = (at + (name === "down" ? 1 : name === "up" ? choices.length - 1 : 0)) % choices.length;
    readline.moveCursor(stdout, 0, -choices.length);
    draw();
  };
  readline.emitKeypressEvents(stdin);
  stdin.setRawMode(true).resume();
  stdin.on("keypress", pressed);
  draw();
});
(async () => {
  console.log(`Hello, ${await ask("Name? ")}!`);
  console.log(`You go ${await choose(["north", "east", "south"])}.`);
  console.log(`Then: ${await ask("Command? ", ["take lamp", "look"])}.`);
  console.log(`${stdout.columns} by ${stdout.rows}, bye`);
})();
