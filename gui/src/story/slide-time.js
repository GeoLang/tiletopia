const HOUR_MILLISECONDS = 3_600_000;
const DEGREES_PER_HOUR = 15;

export function toUtcInput(timestamp) {
  return timestamp ? new Date(timestamp).toISOString().slice(0, 16) : '';
}

export function fromUtcInput(value) {
  return value ? new Date(`${value}Z`).toISOString() : null;
}

export function sunHour(timestamp, longitude) {
  const date = new Date(timestamp);
  const hour = date.getUTCHours() + date.getUTCMinutes() / 60 + longitude / DEGREES_PER_HOUR;
  return (hour + 24) % 24;
}

export function atSunHour(time, longitude, hour) {
  const start = new Date(time.start);
  const utcHour = (hour - longitude / DEGREES_PER_HOUR + 24) % 24;
  const moved = Date.UTC(start.getUTCFullYear(), start.getUTCMonth(), start.getUTCDate()) + utcHour * HOUR_MILLISECONDS;
  const shift = moved - start.getTime();
  return {
    start: new Date(moved).toISOString(),
    stop: time.stop && new Date(new Date(time.stop).getTime() + shift).toISOString(),
  };
}
