// Packs the server program for the app, or reads it back:
//   node pack.cjs <program> <packed file>
//   node pack.cjs -d <packed file>         to standard output
const fs = require("node:fs");
const zlib = require("node:zlib");

const [first, second] = process.argv.slice(2);
if (first === "-d") {
  fs.writeFileSync(1, zlib.brotliDecompressSync(fs.readFileSync(second)));
} else {
  const program = fs.readFileSync(first);
  const { BROTLI_PARAM_QUALITY, BROTLI_PARAM_LGWIN, BROTLI_PARAM_SIZE_HINT } = zlib.constants;
  const params = {
    [BROTLI_PARAM_QUALITY]: 11,
    [BROTLI_PARAM_LGWIN]: 24, // the largest window every reader takes
    [BROTLI_PARAM_SIZE_HINT]: program.length,
  };
  fs.writeFileSync(second, zlib.brotliCompressSync(program, { params }));
}
