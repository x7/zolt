// Shows mistakes when a file is opened or saved, and formats on request.

const { execFile } = require("node:child_process");
const path = require("node:path");
const vscode = require("vscode");

let diagnostics;

function zoltPath() {
  return vscode.workspace.getConfiguration("zolt").get("path", "zolt");
}

function run(args, options, input) {
  return new Promise((resolve) => {
    const child = execFile(zoltPath(), args, options, (error, stdout, stderr) => {
      resolve({ error, stdout, stderr });
    });
    child.stdin.on("error", () => {});
    child.stdin.end(input);
  });
}

let warnedAboutMissing = false;

function warnIfMissing(error) {
  if (error?.code === "ENOENT" && !warnedAboutMissing) {
    warnedAboutMissing = true;
    vscode.window.showWarningMessage(
      "The zolt program was not found. Set its location with the zolt.path setting."
    );
  }
}

async function check(document) {
  if (document.languageId !== "zolt" || document.uri.scheme !== "file") {
    return;
  }
  const folder = path.dirname(document.fileName);
  const { error, stdout } = await run(["check", "--json", document.fileName], { cwd: folder });
  warnIfMissing(error);

  const found = [];
  for (const line of stdout.split("\n")) {
    if (line === "") {
      continue;
    }
    const mistake = JSON.parse(line);
    // Mistakes in imported files show up when those are opened.
    if (path.resolve(folder, mistake.file) !== document.fileName) {
      continue;
    }
    const range = new vscode.Range(
      mistake.line - 1,
      mistake.column - 1,
      mistake.endLine - 1,
      mistake.endColumn - 1
    );
    const message = mistake.help ? `${mistake.message}\n${mistake.help}` : mistake.message;
    const diagnostic = new vscode.Diagnostic(range, message, vscode.DiagnosticSeverity.Error);
    diagnostic.source = "zolt";
    found.push(diagnostic);
  }
  diagnostics.set(document.uri, found);
}

async function format(document) {
  const text = document.getText();
  const { error, stdout } = await run(["fmt", "-"], {}, text);
  warnIfMissing(error);
  if (error || stdout === text) {
    return [];
  }
  const everything = new vscode.Range(document.positionAt(0), document.positionAt(text.length));
  return [vscode.TextEdit.replace(everything, stdout)];
}

function activate(context) {
  diagnostics = vscode.languages.createDiagnosticCollection("zolt");
  context.subscriptions.push(
    diagnostics,
    vscode.workspace.onDidOpenTextDocument(check),
    vscode.workspace.onDidSaveTextDocument(check),
    vscode.workspace.onDidCloseTextDocument((document) => diagnostics.delete(document.uri)),
    vscode.languages.registerDocumentFormattingEditProvider("zolt", {
      provideDocumentFormattingEdits: format,
    })
  );
  vscode.workspace.textDocuments.forEach(check);
}

module.exports = { activate };
