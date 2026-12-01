import { readFile } from "node:fs/promises";

export async function GET() {
  return new Response(await readFile("../install.sh"));
}
