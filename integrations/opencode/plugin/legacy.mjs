// Write the package under its former name, @isac322/kwin-mcp-opencode, into legacy/.
import { cp, mkdir, readFile, rm, writeFile } from "node:fs/promises";

const LEGACY_NAME = "@isac322/kwin-mcp-opencode";
const root = new URL("./", import.meta.url);
const legacy = new URL("legacy/", root);

await rm(legacy, { recursive: true, force: true });
await mkdir(legacy);
for (const path of ["dist", "skill", "test", "LICENSE"]) {
  await cp(new URL(path, root), new URL(path, legacy), { recursive: true });
}
const manifest = JSON.parse(await readFile(new URL("package.json", root), "utf8"));
delete manifest.scripts;
delete manifest.devDependencies;
await writeFile(
  new URL("package.json", legacy),
  `${JSON.stringify({ ...manifest, name: LEGACY_NAME }, null, 2)}\n`,
);
await writeFile(
  new URL("README.md", legacy),
  `# ${LEGACY_NAME}

The former name of [\`${manifest.name}\`](https://www.npmjs.com/package/${manifest.name}). It gets the same releases, and it still registers the MCP server as \`kwin-mcp\` (\`uvx kwin-mcp\`), so existing configurations and permission lists need no change.

New installations should use \`${manifest.name}\`. Configure only one of the two.
`,
);
