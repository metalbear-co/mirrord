// Where every message is before and after each step. Used by the page script and by the preview sheet.
export function placeMessages(steps, start) {
  let resting = [];
  const free = (list, at) => {
    for (let slot = 0; ; slot++) if (!list.some((one) => one.at === at && one.slot === slot)) return slot;
  };
  for (const [message, at] of Object.entries(start)) resting.push({ message, at, slot: free(resting, at) });
  return steps.map(({ sends, clear = [] }) => {
    resting = resting.filter((one) => !clear.includes(one.at));
    const before = resting.map((one) => ({ ...one }));
    const now = resting.map((one) => ({ ...one }));
    const moves = sends.map((send) => {
      const source = now.find((one) => one.message === send.message && one.at === send.from) ?? { message: send.message, at: send.from, slot: free(now, send.from), fresh: true };
      const slot = free(now, send.to);
      if (!send.copy && !source.fresh) now.splice(now.indexOf(source), 1);
      now.push({ message: send.message, at: send.to, slot });
      return { ...send, fresh: Boolean(source.fresh), fromSlot: source.slot, toSlot: slot, key: `${send.message}@${send.from}#${source.slot}` };
    });
    resting = now;
    return { before, moves, after: now.map((one) => ({ ...one })) };
  });
}
