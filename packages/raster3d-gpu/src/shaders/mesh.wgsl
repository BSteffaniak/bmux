// Instances of meshes, lit per vertex.

struct Vertex {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec4<f32>,
}

struct Instance {
    // Local to camera space, by rows.
    @location(3) right: vec4<f32>,
    @location(4) up: vec4<f32>,
    @location(5) forward: vec4<f32>,
    // Local normals to camera space, by rows.
    @location(6) normal_right: vec3<f32>,
    @location(7) normal_up: vec3<f32>,
    @location(8) normal_forward: vec3<f32>,
    @location(9) tint: vec4<f32>,
    @location(10) emissive: f32,
    @location(11) coverage: f32,
    @location(12) flags: u32,
    @location(13) tag: u32,
}

const UNLIT = 1u;
const MIRRORED = 2u;

struct OneSided {
    @invariant @builtin(position) at: vec4<f32>,
    @location(0) color: vec3<f32>,
    @location(1) @interpolate(flat) coverage: f32,
    @location(2) @interpolate(flat) tag: u32,
}

struct TwoSided {
    @invariant @builtin(position) at: vec4<f32>,
    @location(0) front: vec3<f32>,
    @location(1) back: vec3<f32>,
    @location(2) @interpolate(flat) coverage: f32,
    @location(3) @interpolate(flat) mirrored: u32,
    @location(4) @interpolate(flat) tag: u32,
}

fn to_camera(vertex: Vertex, instance: Instance) -> vec3<f32> {
    let position = vec4<f32>(vertex.position, 1.0);
    return vec3<f32>(
        dot(instance.right, position),
        dot(instance.up, position),
        dot(instance.forward, position),
    );
}

fn to_clip(camera: vec3<f32>) -> vec4<f32> {
    return vec4<f32>(
        camera.x * view.scale.x + camera.z * view.scale.y,
        camera.y * view.scale.z + camera.z * view.scale.w,
        view.near.x - camera.z * view.near.y,
        camera.z,
    );
}

// The unit normal of a vertex, and whether it is the surface's own. A transform that flattens
// a mesh gives some normals no direction: the flattened surface's, toward the eye, is used then.
fn to_normal(vertex: Vertex, instance: Instance, camera: vec3<f32>) -> vec4<f32> {
    let normal = vec3<f32>(
        dot(instance.normal_right, vertex.normal),
        dot(instance.normal_up, vertex.normal),
        dot(instance.normal_forward, vertex.normal),
    );
    let squared = dot(normal, normal);
    if squared > 1e-12 {
        return vec4<f32>(normal * inverseSqrt(squared), 0.0);
    }
    var best = vec3<f32>(0.0);
    for (var column = 0u; column < 3u; column++) {
        let image = vec3<f32>(
            instance.normal_right[column],
            instance.normal_up[column],
            instance.normal_forward[column],
        );
        if dot(image, image) > dot(best, best) {
            best = image;
        }
    }
    let length_squared = dot(best, best);
    if length_squared <= 0.0 {
        return vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }
    best *= inverseSqrt(length_squared);
    return vec4<f32>(select(best, -best, dot(best, camera) > 0.0), 1.0);
}

fn shade(base: vec3<f32>, normal: vec3<f32>, instance: Instance) -> vec3<f32> {
    if (instance.flags & UNLIT) != 0u {
        return base;
    }
    let ambient = view.toward.w;
    let direct = (1.0 - ambient) * max(dot(normal, view.toward.xyz), 0.0);
    let factor = direct * view.light.xyz + ambient;
    return base * mix(factor, vec3<f32>(1.0), instance.emissive);
}

@vertex fn vertex(vertex: Vertex, instance: Instance) -> OneSided {
    let camera = to_camera(vertex, instance);
    let normal = to_normal(vertex, instance, camera).xyz;
    let base = vertex.color.rgb * instance.tint.rgb;
    return OneSided(to_clip(camera), shade(base, normal, instance), instance.coverage, instance.tag);
}

@vertex fn vertex_two_sided(vertex: Vertex, instance: Instance) -> TwoSided {
    let camera = to_camera(vertex, instance);
    let normal = to_normal(vertex, instance, camera);
    let base = vertex.color.rgb * instance.tint.rgb;
    let front = shade(base, normal.xyz, instance);
    var back = front;
    if normal.w == 0.0 {
        back = shade(base, -normal.xyz, instance);
    }
    let mirrored = instance.flags & MIRRORED;
    return TwoSided(to_clip(camera), front, back, instance.coverage, mirrored, instance.tag);
}

@fragment fn solid(in: OneSided) -> Pixel {
    return Pixel(kept(in.color), in.tag);
}

@fragment fn dithered(in: OneSided) -> Pixel {
    if left_out(in.at, in.coverage) {
        discard;
    }
    return Pixel(kept(in.color), in.tag);
}

@fragment fn two_sided(in: TwoSided, @builtin(front_facing) counter_clockwise: bool) -> Pixel {
    if left_out(in.at, in.coverage) {
        discard;
    }
    let front = counter_clockwise == (in.mirrored == 0u);
    return Pixel(kept(select(in.back, in.front, front)), in.tag);
}
