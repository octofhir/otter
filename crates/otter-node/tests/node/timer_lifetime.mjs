// Install the timer globals before loading diagnostics or the promise API.
const interval = setInterval(() => { throw new Error('cancelled timer fired'); }, 3600000);
clearInterval(interval);
const timers = process.getBuiltinModule('timers');
if (setInterval !== timers.setInterval) throw new Error('timer identity');

for (const schedule of [setImmediate, setInterval, setTimeout]) {
  let code;
  try {
    schedule(1, 1);
  } catch (error) {
    code = error.code;
  }
  if (code !== 'ERR_INVALID_ARG_TYPE') throw new Error('callback validation');
}

const util = process.getBuiltinModule('util');
if (!util.inspect(interval).includes('Timeout')) throw new Error('timer inspection');
if (util.promisify(setTimeout) !== timers.promises.setTimeout ||
    util.promisify(setImmediate) !== timers.promises.setImmediate)
  throw new Error('custom promisification');

const { AsyncResource, createHook } = process.getBuiltinModule('async_hooks');
const destroyed = [];
const hook = createHook({ destroy(id) { destroyed.push(id); } }).enable();
const resource = new AsyncResource('test');
resource.emitDestroy();
resource.emitDestroy();
const timer = setInterval(() => {}, 3600000);
clearInterval(timer);
clearInterval(timer);
hook.disable();
if (destroyed.length !== 2 || destroyed[0] !== resource.asyncId() ||
    destroyed[1] === destroyed[0]) throw new Error('duplicate or missing destroy');
