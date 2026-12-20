// RayTrace: a small ray tracer (spheres and a checkered plane, two lights,
// shadows and reflections) in the style of Octane's raytrace, written for
// this harness with ES classes, many short-lived vector objects and
// polymorphic shape intersection.
(function () {
  class Vec {
    constructor(x, y, z) { this.x = x; this.y = y; this.z = z; }
    add(v) { return new Vec(this.x + v.x, this.y + v.y, this.z + v.z); }
    sub(v) { return new Vec(this.x - v.x, this.y - v.y, this.z - v.z); }
    scale(s) { return new Vec(this.x * s, this.y * s, this.z * s); }
    dot(v) { return this.x * v.x + this.y * v.y + this.z * v.z; }
    cross(v) {
      return new Vec(this.y * v.z - this.z * v.y, this.z * v.x - this.x * v.z, this.x * v.y - this.y * v.x);
    }
    length() { return Math.sqrt(this.dot(this)); }
    norm() { var l = this.length(); return l === 0 ? this : this.scale(1 / l); }
  }

  class Color {
    constructor(r, g, b) { this.r = r; this.g = g; this.b = b; }
    add(c) { return new Color(this.r + c.r, this.g + c.g, this.b + c.b); }
    mul(c) { return new Color(this.r * c.r, this.g * c.g, this.b * c.b); }
    scale(s) { return new Color(this.r * s, this.g * s, this.b * s); }
    clamp() {
      return new Color(Math.min(1, Math.max(0, this.r)), Math.min(1, Math.max(0, this.g)),
        Math.min(1, Math.max(0, this.b)));
    }
  }
  var BLACK = new Color(0, 0, 0), WHITE = new Color(1, 1, 1), GREY = new Color(0.5, 0.5, 0.5);

  class Solid {
    constructor(color, reflect) { this.color = color; this.reflect = reflect; }
    surface(pos) { return this.color; }
  }
  class Checker {
    constructor() { this.reflect = 0.3; }
    surface(pos) {
      return (Math.floor(pos.z) + Math.floor(pos.x)) % 2 !== 0 ? WHITE : BLACK;
    }
  }

  class Sphere {
    constructor(center, radius, material) {
      this.center = center;
      this.radius2 = radius * radius;
      this.material = material;
    }
    intersect(ray) {
      var eo = this.center.sub(ray.start);
      var v = eo.dot(ray.dir);
      if (v < 0) return null;
      var disc = this.radius2 - (eo.dot(eo) - v * v);
      if (disc < 0) return null;
      var dist = v - Math.sqrt(disc);
      return dist <= 0 ? null : { thing: this, ray: ray, dist: dist };
    }
    normal(pos) { return pos.sub(this.center).norm(); }
  }
  class Plane {
    constructor(normal, offset, material) {
      this.n = normal;
      this.offset = offset;
      this.material = material;
    }
    intersect(ray) {
      var denom = this.n.dot(ray.dir);
      if (denom > 0) return null;
      var dist = (this.n.dot(ray.start) + this.offset) / -denom;
      return { thing: this, ray: ray, dist: dist };
    }
    normal(pos) { return this.n; }
  }

  class Camera {
    constructor(pos, lookAt) {
      this.pos = pos;
      var down = new Vec(0, -1, 0);
      this.forward = lookAt.sub(pos).norm();
      this.right = this.forward.cross(down).norm().scale(1.5);
      this.up = this.forward.cross(this.right).norm().scale(1.5);
    }
  }

  var MAX_DEPTH = 4;

  class Tracer {
    constructor(scene) { this.scene = scene; }
    intersections(ray) {
      var closest = Infinity, best = null;
      var things = this.scene.things;
      for (var i = 0; i < things.length; i++) {
        var inter = things[i].intersect(ray);
        if (inter != null && inter.dist < closest) {
          best = inter;
          closest = inter.dist;
        }
      }
      return best;
    }
    testRay(ray) {
      var isect = this.intersections(ray);
      return isect != null ? isect.dist : undefined;
    }
    traceRay(ray, depth) {
      var isect = this.intersections(ray);
      return isect == null ? BLACK : this.shade(isect, depth);
    }
    shade(isect, depth) {
      var d = isect.ray.dir;
      var pos = d.scale(isect.dist).add(isect.ray.start);
      var normal = isect.thing.normal(pos);
      var reflectDir = d.sub(normal.scale(2 * normal.dot(d)));
      var natural = BLACK.add(this.lightColor(isect.thing, pos, normal, reflectDir));
      var reflected = depth >= MAX_DEPTH ? GREY
        : this.traceRay({ start: pos.add(reflectDir.scale(0.001)), dir: reflectDir }, depth + 1)
          .scale(isect.thing.material.reflect);
      return natural.add(reflected);
    }
    lightColor(thing, pos, normal, rd) {
      var color = BLACK;
      var lights = this.scene.lights;
      for (var i = 0; i < lights.length; i++) {
        var light = lights[i];
        var ldis = light.pos.sub(pos);
        var livec = ldis.norm();
        var neatIsect = this.testRay({ start: pos.add(livec.scale(0.001)), dir: livec });
        var inShadow = neatIsect !== undefined && neatIsect <= ldis.length();
        if (inShadow) continue;
        var illum = livec.dot(normal);
        var lcolor = illum > 0 ? light.color.scale(illum) : BLACK;
        var specular = livec.dot(rd.norm());
        var scolor = specular > 0 ? light.color.scale(Math.pow(specular, 40)) : BLACK;
        color = color.add(thing.material.surface(pos).mul(lcolor)).add(scolor.scale(0.6));
      }
      return color;
    }
  }

  function render(width, height) {
    var scene = {
      things: [
        new Plane(new Vec(0, 1, 0), 0, new Checker()),
        new Sphere(new Vec(0, 1, -0.25), 1, new Solid(new Color(0.9, 0.9, 0.9), 0.6)),
        new Sphere(new Vec(-1, 0.5, 1.5), 0.5, new Solid(new Color(0.8, 0.2, 0.2), 0.3)),
        new Sphere(new Vec(1.5, 0.4, 0.8), 0.4, new Solid(new Color(0.2, 0.3, 0.9), 0.2)),
      ],
      lights: [
        { pos: new Vec(-2, 2.5, 0), color: new Color(0.49, 0.07, 0.07) },
        { pos: new Vec(1.5, 2.5, 1.5), color: new Color(0.07, 0.07, 0.49) },
        { pos: new Vec(0, 3.5, 0), color: new Color(0.21, 0.21, 0.35) },
      ],
    };
    var camera = new Camera(new Vec(3, 2, 4), new Vec(-1, 0.5, 0));
    var tracer = new Tracer(scene);
    var checksum = 0;
    for (var y = 0; y < height; y++) {
      for (var x = 0; x < width; x++) {
        var rx = (x - width / 2) / 2 / width;
        var ry = -(y - height / 2) / 2 / height;
        var dir = camera.forward.add(camera.right.scale(rx).add(camera.up.scale(ry))).norm();
        var c = tracer.traceRay({ start: camera.pos, dir: dir }, 0).clamp();
        checksum = (checksum + Math.floor(c.r * 255) * 3 + Math.floor(c.g * 255) * 5 + Math.floor(c.b * 255) * 7) % 1000000007;
      }
    }
    return checksum;
  }

  return String(render(96, 96));
})();
