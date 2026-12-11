"""Synthetic source programs and boundary inputs for the Week 67 corpus."""

from dataclasses import dataclass
import random
from textwrap import dedent


@dataclass(frozen=True)
class Family:
    name: str
    python: str
    rust: str
    inputs: tuple[tuple, ...]

    def source(self, language, variant):
        template = self.python if language == "python" else self.rust
        return dedent(template).strip().replace("@", str(variant)) + "\n"


FAMILIES = (
    Family("clamp_level", """
        def clamp_level(value: int) -> int:
            assert value >= -8192
            level = 0 if value < 0 else (@ if value > @ else value)
            assert 0 <= level <= @
            return level
    """, """
        pub fn clamp_level(value: i64) -> i64 {
            assert!(value >= -8192);
            let level = if value < 0 { 0 } else if value > @ { @ } else { value };
            assert!(0 <= level && level <= @);
            level
        }
    """, ((-8192,), (-1,), (0,), (1,), ("@",), ("@+",), (8192,))),
    Family("calibrate_sensor", """
        def calibrate_sensor(raw: int, enabled: bool) -> int:
            assert -128 <= raw <= 128
            shifted: int = raw + 128
            reading = shifted * @ if enabled else 0
            assert reading >= 0
            assert enabled or reading == 0
            return reading
    """, """
        pub fn calibrate_sensor(raw: i64, enabled: bool) -> i64 {
            assert!(-128 <= raw && raw <= 128);
            let shifted: i64 = raw + 128;
            let reading = if enabled { shifted * @ } else { 0 };
            assert!(reading >= 0);
            assert!(enabled || reading == 0);
            reading
        }
    """, ((-128, True), (-127, True), (0, True), (127, False), (128, True), (128, False))),
    Family("can_dispatch", """
        def can_dispatch(queue: int, online: bool, paused: bool) -> bool:
            assert queue >= 0
            ready = online and not paused and queue >= @
            assert not ready or online
            return ready
    """, """
        pub fn can_dispatch(queue: i64, online: bool, paused: bool) -> bool {
            assert!(queue >= 0);
            let ready = online && !paused && queue >= @;
            assert!(!ready || online);
            ready
        }
    """, ((0, True, False), ("@-", True, False), ("@", True, False),
          ("@+", False, False), ("@+", True, True), (8192, True, False))),
    Family("within_guard_band", """
        def within_guard_band(reading: int, enabled: bool) -> bool:
            assert enabled or reading != -8192
            accepted = enabled and -@ < reading < @
            assert not accepted or reading != @
            return accepted
    """, """
        pub fn within_guard_band(reading: i64, enabled: bool) -> bool {
            assert!(enabled || reading != -8192);
            let accepted = enabled && -@ < reading && reading < @;
            assert!(!accepted || reading != @);
            accepted
        }
    """, (("-@", True), ("-@+", True), (0, False), (0, True), ("@-", True), ("@", True))),
    Family("dead_zone", """
        def dead_zone(value: int) -> int:
            assert -8192 <= value <= 8192
            if value < -@:
                return value + @
            if value > @:
                return value - @
            return 0
    """, """
        pub fn dead_zone(value: i64) -> i64 {
            assert!(-8192 <= value && value <= 8192);
            if value < -@ {
                return value + @;
            }
            if value > @ {
                return value - @;
            }
            0
        }
    """, ((-8192,), ("-@-",), ("-@",), (0,), ("@",), ("@+",), (8192,))),
    Family("tiered_charge", """
        def tiered_charge(units: int, member: bool) -> int:
            assert 0 <= units <= 8192
            reserved = units if units < @ else @
            extra = units - reserved
            total = reserved * 2 + extra * (3 if member else 5)
            assert total >= units * 2
            return total
    """, """
        pub fn tiered_charge(units: i64, member: bool) -> i64 {
            assert!(0 <= units && units <= 8192);
            let reserved = if units < @ { units } else { @ };
            let extra = units - reserved;
            let total = reserved * 2 + extra * (if member { 3 } else { 5 });
            assert!(total >= units * 2);
            total
        }
    """, ((0, False), ("@-", False), ("@", True), ("@+", True), ("@+", False), (8192, False))),
    Family("rate_limit", """
        def rate_limit(delta: int, emergency: bool) -> int:
            assert -8192 <= delta <= 8192
            limit = @ * 2 if emergency else @
            capped = -limit if delta < -limit else (limit if delta > limit else delta)
            assert -@ * 2 <= capped <= @ * 2
            return capped
    """, """
        pub fn rate_limit(delta: i64, emergency: bool) -> i64 {
            assert!(-8192 <= delta && delta <= 8192);
            let limit: i64 = if emergency { @ * 2 } else { @ };
            let capped = if delta < -limit { -limit } else if delta > limit { limit } else { delta };
            assert!(-@ * 2 <= capped && capped <= @ * 2);
            capped
        }
    """, ((-8192, False), ("-@", False), ("@+", False), ("@+", True), (0, True), (8192, True))),
    Family("select_channel", """
        def select_channel(signal: int, inverted: bool) -> int:
            assert -8192 <= signal <= 8192
            if signal >= @:
                return 0 if inverted else 2
            elif signal <= -@:
                return 2 if inverted else 0
            else:
                return 1
    """, """
        pub fn select_channel(signal: i64, inverted: bool) -> i64 {
            assert!(-8192 <= signal && signal <= 8192);
            if signal >= @ {
                if inverted { 0 } else { 2 }
            } else if signal <= -@ {
                if inverted { 2 } else { 0 }
            } else {
                1
            }
        }
    """, (("-@", False), ("-@", True), ("-@+", False), ("@-", True), ("@", False), ("@", True))),
)

# Offsets from a variant's positive and negative threshold, where applicable.
BOUNDARIES = {"@-": (1, -1), "@": (1, 0), "@+": (1, 1),
              "-@-": (-1, -1), "-@": (-1, 0), "-@+": (-1, 1)}
VARIANTS_PER_LANGUAGE = 256
MAX_SAMPLES = len(FAMILIES) * 2 * VARIANTS_PER_LANGUAGE


def samples(count, seed):
    rng = random.Random(seed)
    variants = list(range(VARIANTS_PER_LANGUAGE))
    rng.shuffle(variants)
    candidates = (
        (family, language, 2 + 2 * variant + parity)
        for variant in variants
        for family in FAMILIES
        for parity, language in enumerate(("python", "rust"))
    )
    for index, (family, language, variant) in enumerate(candidates):
        if index == count:
            return
        inputs = [
            tuple(BOUNDARIES[x][0] * variant + BOUNDARIES[x][1] if isinstance(x, str) else x
                  for x in args)
            for args in family.inputs
        ]
        yield {
            "id": f"{family.name}_{language}_{variant:03}",
            "family": family.name,
            "language": language,
            "source": family.source(language, variant),
            "inputs": inputs,
        }
