// pi's own read, bash, edit and write tools, with every file and process inside the task container.
// There is no local fallback: a failed bridge is a failed tool call.
import { readFileSync } from "node:fs";
import { request } from "node:http";
import { join } from "node:path";
import {
	createBashToolDefinition,
	createEditToolDefinition,
	createReadToolDefinition,
	createWriteToolDefinition,
	type ExtensionAPI,
} from "@earendil-works/pi-coding-agent";

const cwd: string = "__REMOTE_CWD__";
const local = JSON.parse(readFileSync(join(process.env.PI_CODING_AGENT_DIR!, "models.json"), "utf8")).providers.local;

type Result = { code: number; stdout: string; stderr: string };

// Why: fetch gives up after 300 s without headers; a build in the container can take longer.
function remote(body: { command: string; bash?: boolean; timeout?: number }): Promise<Result> {
	return new Promise((resolve, reject) => {
		const req = request(
			local.baseUrl.replace(/\/v1$/, "/tool"),
			{ method: "POST", headers: { Authorization: "Bearer " + local.apiKey } },
			(res) => {
				const chunks: Buffer[] = [];
				res.on("data", (d) => chunks.push(d));
				res.on("error", reject);
				res.on("end", () => {
					const text = Buffer.concat(chunks).toString();
					if (res.statusCode === 200) resolve(JSON.parse(text));
					else reject(new Error("container call failed: " + text));
				});
			},
		);
		req.on("error", reject);
		const data = Buffer.from(JSON.stringify(body));
		req.setHeader("Content-Length", data.length);
		req.end(data);
	});
}

const quote = (s: string) => "'" + s.replaceAll("'", "'\\''") + "'";

async function sh(command: string): Promise<string> {
	const r = await remote({ command });
	if (r.code !== 0) throw new Error(r.stderr.trim() || "exit " + r.code);
	return r.stdout;
}

async function access(path: string, flags: string) {
	const p = quote(path);
	const r = await remote({ command: `[ -e ${p} ] || exit 44; ${flags.split("").map((f) => `[ -${f} ${p} ]`).join(" && ")}` });
	if (r.code === 44) throw Object.assign(new Error("ENOENT: no such file or directory, access '" + path + "'"), { code: "ENOENT" });
	if (r.code !== 0) throw new Error("EACCES: permission denied, access '" + path + "'");
}

// shortcut: files are read whole up to 50 MB, use createReadStream if a task needs offsets beyond that
const readFile = async (path: string) => Buffer.from(await sh(`head -c 52428800 ${quote(path)} | base64`), "base64");

const MAGIC: [string, string][] = [
	["89504e47", "image/png"],
	["ffd8ff", "image/jpeg"],
	["47494638", "image/gif"],
	["52494646", "image/webp"],
];
async function detectImageMimeType(path: string) {
	const head = Buffer.from(await sh(`head -c 12 ${quote(path)} | base64`), "base64");
	const type = MAGIC.find(([m]) => head.toString("hex").startsWith(m))?.[1];
	return type === "image/webp" && head.toString("latin1", 8, 12) !== "WEBP" ? null : (type ?? null);
}

// Why: Linux caps one argument at 128 KiB, so content goes over in pieces and lands in one cat,
// which keeps the target's mode and leaves it untouched if a piece fails.
async function writeFile(path: string, content: string) {
	const data = Buffer.from(content);
	const part = (await sh("mktemp /tmp/pi-write-XXXXXX")).trim();
	for (let i = 0; i < data.length; i += 60000)
		await sh(`printf %s ${data.subarray(i, i + 60000).toString("base64")} | base64 -d >> ${part}`);
	await sh(`cat ${part} > ${quote(path)} && rm -f ${part}`);
}

export default function (pi: ExtensionAPI) {
	const tools = [
		createReadToolDefinition(cwd, { operations: { readFile, detectImageMimeType, access: (p) => access(p, "r") } }),
		createBashToolDefinition(cwd, {
			exposeSessionEnvironment: false,
			operations: {
				exec: async (command, _cwd, { onData, timeout }) => {
					const r = await remote({ command, bash: true, timeout });
					onData(Buffer.from(r.stdout + r.stderr));
					if (timeout && (r.code === 124 || r.code === 137)) throw new Error("timeout:" + timeout);
					return { exitCode: r.code };
				},
			},
		}),
		createEditToolDefinition(cwd, { operations: { readFile, writeFile, access: (p) => access(p, "rw") } }),
		createWriteToolDefinition(cwd, {
			operations: { writeFile, mkdir: (d) => sh(`mkdir -p ${quote(d)}`).then(() => {}) },
		}),
	];
	for (const tool of tools)
		pi.registerTool({
			...tool,
			// Why: a tool prefers ctx.cwd, which is the empty host directory pi was started in.
			execute: (id: string, params: any, signal: any, onUpdate: any, ctx: any) =>
				(tool as any).execute(id, params, signal, onUpdate, Object.create(ctx, { cwd: { value: cwd } })),
		} as any);
	pi.on("before_agent_start", (event) => ({ systemPrompt: event.systemPrompt.replaceAll(process.cwd(), cwd) }));
}
