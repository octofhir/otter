// Each factory receives a browser-compatible library and immutable input bytes.
const workloads = {
  "json-parse"(_, input) {
    return () => JSON.parse(input);
  },

  "ts-zod"(ts, files) {
    const {config} = files;
    const options = ts.convertCompilerOptionsFromJson(config.compilerOptions, "/").options;
    const readFile = name => files[name];
    return function compileZod() {
      const output = Object.create(null);
      const host = {
        getSourceFile(name, target) {
          const text = readFile(name);
          return text === undefined ? undefined : ts.createSourceFile(name, text, target);
        },
        getDefaultLibFileName: opts => "/lib/" + ts.getDefaultLibFileName(opts),
        getCurrentDirectory: () => "/",
        getCanonicalFileName: name => name,
        useCaseSensitiveFileNames: () => true,
        getNewLine: () => "\n",
        readFile,
        fileExists: name => Object.hasOwn(files, name),
        writeFile: (name, text) => { output[name] = text; },
      };
      const program = ts.createProgram(["/src/index.ts"], options, host);
      const diagnostics = ts.getPreEmitDiagnostics(program);
      const emit = program.emit();
      if (diagnostics.length || emit.diagnostics.length || emit.emitSkipped) {
        throw Error(ts.flattenDiagnosticMessageText(
          (diagnostics[0] || emit.diagnostics[0]).messageText, "\n"));
      }
      return Object.keys(output).sort().map(name => [name.replace(/^\//, ""), output[name]]);
    };
  },

  "acorn-jquery"(acorn, input) {
    return function parseJQuery() {
      return acorn.parse(input, {ecmaVersion: 2020});
    };
  },

  "terser-backbone"(terser, input) {
    return function minifyBackbone() {
      return terser.minify_sync(input, {compress: true, mangle: true}).code;
    };
  },

  "marked-handbook"(marked, input) {
    return function renderHandbook() {
      return input.map(text => marked.parse(text, {gfm: true}));
    };
  },

  "xml-icons"(xml, input) {
    const parser = new xml.XMLParser({ignoreAttributes: false, preserveOrder: true});
    return function parseIcons() {
      return parser.parse(input);
    };
  },

  "diff-bootstrap"(diff, [before, after]) {
    return function makeBootstrapPatch() {
      return diff.createTwoFilesPatch("bootstrap-beta.css", "bootstrap.css", before, after);
    };
  },

  "csv-weather"(dsv, input) {
    return function aggregateWeather() {
      const rows = dsv.csvParse(input, row => [row.date.slice(0, 7), +row.precipitation, +row.temp_max, row.weather]);
      const months = new Map();
      for (const [date, rain, high, weather] of rows) {
        let month = months.get(date);
        if (month === undefined) {
          month = [0, 0, 0, 0];
          months.set(date, month);
        }
        month[0]++;
        month[1] += Math.round(rain * 10);
        month[2] = Math.max(month[2], Math.round(high * 10));
        if (weather === "rain") month[3]++;
      }
      return Array.from(months);
    };
  },

  "geo-counties"(topo, input) {
    function boundsOfCounty(county) {
      if (county.geometry === null) return [county.id, null];
      const bounds = [Infinity, Infinity, -Infinity, -Infinity];
      const polygons = county.geometry.type === "Polygon" ? [county.geometry.coordinates] : county.geometry.coordinates;
      for (const polygon of polygons) {
        for (const ring of polygon) {
          for (const point of ring) {
            bounds[0] = Math.min(bounds[0], point[0]);
            bounds[1] = Math.min(bounds[1], point[1]);
            bounds[2] = Math.max(bounds[2], point[0]);
            bounds[3] = Math.max(bounds[3], point[1]);
          }
        }
      }
      return [county.id, ...bounds.map(value => Math.round(value * 1e6))];
    }
    return function decodeCounties() {
      const topology = JSON.parse(input);
      return topo.feature(topology, topology.objects.counties).features.map(boundsOfCounty);
    };
  },

  "semver-lock"(library, input) {
    const semver = library.default;
    const installed = new Map();
    const edges = [];
    for (const [path, pkg] of Object.entries(JSON.parse(input).packages)) {
      if (path && pkg.version) {
        const name = pkg.name || path.slice(path.lastIndexOf("node_modules/") + 13);
        if (!installed.has(name)) installed.set(name, []);
        installed.get(name).push(pkg.version);
      }
      for (const [name, range] of Object.entries({...pkg.dependencies, ...pkg.optionalDependencies})) {
        edges.push([path, name, range]);
      }
    }
    return function resolveRanges() {
      return edges.map(([path, name, range]) =>
        [path, name, range, semver.maxSatisfying(installed.get(name) || [], range)]);
    };
  },

  "json-response"(_library, input) {
    const rows = JSON.parse(input);
    const pages = [];
    for (let start = 0; start < rows.length; start += 64) {
      pages.push({offset: start, total: rows.length, records: rows.slice(start, start + 64)});
    }
    return function serializePages() {
      return pages.map(page => JSON.stringify(page));
    };
  },

  "pako-movies"(pako, input) {
    return function zipCatalog() {
      const compressed = pako.gzip(input);
      if (pako.ungzip(compressed, {to: "string"}) !== input) throw Error("gzip round-trip");
      return compressed;
    };
  },

  "css-live"(postcss, input) {
    const retained = [];
    return function refreshCssIndex() {
      const generation = input.map(text => {
        const root = postcss.parse(text);
        const declarations = new Map();
        root.walkDecls(decl => {
          declarations.set(decl.prop, (declarations.get(decl.prop) || 0) + 1);
        });
        return {root, index: Array.from(declarations).sort()};
      });
      if (retained.length === 3) retained.shift();
      retained.push(generation);
      return generation.map(({root, index}) => [root.toString(), index]);
    };
  },

  "maps-live"(sourceMap, input) {
    const retained = [];
    return function refreshSourceMaps() {
      const generation = input.map(text => new sourceMap.SourceMapConsumer(text));
      if (retained.length === 3) retained.shift();
      retained.push(generation);
      return generation.map(map => {
        let total = 0;
        const translated = [];
        map.eachMapping(mapping => {
          if ((total++ & 127) === 0) {
            translated.push(map.originalPositionFor({line: mapping.generatedLine, column: mapping.generatedColumn}));
          }
        });
        return [total, translated];
      });
    };
  },

  "json-live"(_lib, input) {
    const retained = [];
    return function refreshFlightIndex(step) {
      const flights = JSON.parse(input[step % input.length]);
      const origins = new Map();
      for (const flight of flights) {
        let bucket = origins.get(flight.origin);
        if (bucket === undefined) {
          bucket = [];
          origins.set(flight.origin, bucket);
        }
        bucket.push(flight);
      }
      if (retained.length === 6) retained.shift();
      retained.push(origins);
      return Array.from(origins, ([origin, bucket]) => {
        let miles = 0, delay = 0;
        for (const flight of bucket) {
          miles += +flight.distance;
          delay += +flight.delay;
        }
        return [origin, bucket.length, miles, delay];
      }).sort();
    };
  },
};
