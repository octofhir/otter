'use strict';

// Wire the shared timer lists to the engine as soon as an internal consumer
// loads them. HTTP and streams can schedule a timeout without ever loading
// the public node:timers module.
const lists = require('internal/otter/timers_lists');
const binding = require('internal/otter/timers_binding');

// Otter drains ticks with the microtask queue at the end of this turn.
const { processImmediate, processTimers } = lists.getTimerCallbacks(() => {});
binding.setupTimers(processImmediate, processTimers);
//
// In Node the loop reaches its check phase every turn and drains the immediate
// queue whether or not anything was put on it. Here the check phase is one
// engine immediate that has to be armed, and the only moment that is known is
// when an `Immediate` is constructed — which is what appends it to the queue.
class Immediate extends lists.Immediate {
  constructor(...args) {
    super(...args);
    binding.armCheckPhase();
  }
}

module.exports = { ...lists, Immediate };
