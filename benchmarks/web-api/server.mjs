import http from "node:http";
import fs from "node:fs";
import { build } from "./application.mjs";
import { run } from "./server-core.mjs";

const [, , framework, dataPath, upstreamPort] = process.argv;

run({ http, fs, build, framework, dataPath, upstreamPort, load: (name) => import(name) });
