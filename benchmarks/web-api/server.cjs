const http = require("node:http");
const fs = require("node:fs");
const { build } = require("./application.cjs");
const { run } = require("./server-core.cjs");
const [, , framework, dataPath, upstreamPort] = process.argv;

run({ http, fs, build, framework, dataPath, upstreamPort, load(name) {
  const exports = require(name);
  return { default: exports, ...exports };
}});
