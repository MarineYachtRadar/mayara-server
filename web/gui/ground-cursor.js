// The keyboard cursor's place on the ground. No DOM access, so node tests can
// import it.

export { GroundCursor, destination };

import { bearingDistance, EARTH_RADIUS_M } from "./target-summary.js";

/**
 * The lat/lon (degrees) reached from one lat/lon by going `distance` metres
 * in the direction `bearing` (radians true); the inverse of `bearingDistance`.
 */
function destination(fromLat, fromLon, bearing, distance) {
  const lat1 = (fromLat * Math.PI) / 180;
  const angular = distance / EARTH_RADIUS_M;
  const lat2 = Math.asin(
    Math.sin(lat1) * Math.cos(angular) + Math.cos(lat1) * Math.sin(angular) * Math.cos(bearing)
  );
  const dLon = Math.atan2(
    Math.sin(bearing) * Math.sin(angular) * Math.cos(lat1),
    Math.cos(angular) - Math.sin(lat1) * Math.sin(lat2)
  );
  return { lat: (lat2 * 180) / Math.PI, lon: fromLon + (dLon * 180) / Math.PI };
}

/**
 * A spot that stays put on the ground while the boat moves and turns.
 *
 * It is held as well as the boat's own data allow: as a lat/lon with a
 * position and a heading, as a true bearing and distance with only a heading,
 * and otherwise relative to the bow.
 *
 * `ship` is `{ lat, lon, heading }` with the heading in radians true; any of
 * them may be null.
 */
class GroundCursor {
  constructor(relativeBearing, distance, ship) {
    this.relativeBearing = relativeBearing;
    this.distance = distance;
    this.trueBearing = null;
    this.position = null;
    this.#anchor(ship);
  }

  /** Bearing relative to the bow (radians) and distance (metres) from `ship`. */
  from(ship) {
    if (ship.heading !== null) {
      if (this.position && ship.lat !== null && ship.lon !== null) {
        const { bearing, distance } = bearingDistance(
          ship.lat,
          ship.lon,
          this.position.lat,
          this.position.lon
        );
        this.trueBearing = bearing;
        this.distance = distance;
      }
      if (this.trueBearing !== null) {
        this.relativeBearing = this.trueBearing - ship.heading;
      }
    }
    this.#anchor(ship);
    return { relativeBearing: this.relativeBearing, distance: this.distance };
  }

  // Hold on to the ground as soon as the boat's data allow it
  #anchor(ship) {
    if (ship.heading === null) return;
    this.trueBearing ??= this.relativeBearing + ship.heading;
    if (ship.lat === null || ship.lon === null) return;
    this.position ??= destination(ship.lat, ship.lon, this.trueBearing, this.distance);
  }
}
