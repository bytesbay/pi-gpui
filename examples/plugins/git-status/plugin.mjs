import { execFileSync } from "node:child_process";
import readline from "node:readline";

function readGitStatus(cwd) {
  try {
    const branch = execFileSync("git", ["rev-parse", "--abbrev-ref", "HEAD"], {
      cwd,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
    }).trim();
    const porcelain = execFileSync("git", ["status", "--porcelain"], {
      cwd,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
    }).trim();
    return porcelain ? `${branch} *` : branch;
  } catch {
    return "";
  }
}

function emitStatus(cwd) {
  const text = readGitStatus(cwd || process.cwd());
  process.stdout.write(JSON.stringify({ type: "status", text }) + "\n");
}

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on("line", (line) => {
  try {
    const msg = JSON.parse(line);
    if (msg.type === "session" || msg.type === "session_changed" || msg.type === "init") {
      emitStatus(msg.cwd || msg.projectDir);
    }
  } catch {
    // Ignore malformed lines
  }
});

emitStatus(process.cwd());