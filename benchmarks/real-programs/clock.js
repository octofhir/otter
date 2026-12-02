// The only host adaptation is printing to the shell. performance.now is shared.
const benchLog = typeof print === "function" ? print : line => console.log(line);
const benchStart = performance.now();
