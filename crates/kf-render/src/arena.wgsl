struct View {
    right: vec4f,
    up: vec4f,
    forward: vec4f,
    projection: vec4f,
}
@group(0) @binding(0) var<uniform> view: View;

@vertex fn fullscreen(@builtin(vertex_index) n: u32) -> @builtin(position) vec4f {
    let corners = array(vec2f(-1, -1), vec2f(3, -1), vec2f(-1, 3));
    return vec4f(corners[n], 0, 1);
}

fn view_ray(pixel: vec2f) -> vec3f {
    let ndc = pixel / view.projection.xy * vec2f(2, -2) + vec2f(-1, 1);
    return normalize(vec3f(ndc * view.projection.zw, 1));
}

@fragment fn arena(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
    let eye_ray = view_ray(pixel.xy);
    let ray = view.right.xyz * eye_ray.x + view.up.xyz * eye_ray.y + view.forward.xyz * eye_ray.z;
    let horizon = vec3f(0.045, 0.074, 0.092);
    let sky = mix(horizon, vec3f(0.015, 0.025, 0.039), smoothstep(0.0, 0.68, ray.y));
    let dist = -4.0 / min(ray.y, -0.0001);
    let floor_pos = ray.xz * dist / 2.0;
    let grid_dist = abs(fract(floor_pos + 0.5) - 0.5);
    let grid_width = clamp(fwidth(floor_pos) * 0.7, vec2f(0.005), vec2f(0.2));
    let grid = 1.0 - smoothstep(vec2f(0), grid_width, grid_dist);
    let floor = vec3f(0.024, 0.043, 0.058) + vec3f(0.027, 0.038, 0.047) * max(grid.x, grid.y);
    let fog = 1.0 - smoothstep(8.0, 60.0, dist);
    return vec4f(mix(sky, floor, fog), 1);
}

struct SphereVertex {
    @builtin(position) pixel: vec4f,
    @location(0) @interpolate(flat) sphere: vec4f,
}

@vertex fn sphere_quad(@builtin(vertex_index) n: u32, @location(0) instance: vec4f) -> SphereVertex {
    let center = vec3f(dot(instance.xyz, view.right.xyz), dot(instance.xyz, view.up.xyz), dot(instance.xyz, view.forward.xyz));
    let radius = instance.w;
    var lower = vec2f(-1.0);
    var upper = vec2f(1.0);
    if center.z + radius <= 0.0 {
        lower = vec2f(2.0);
        upper = lower;
    } else if center.z > radius {
        // Tangents to the sphere projected onto each camera plane bound the quad.
        let denom = center.z * center.z - radius * radius;
        let root = radius * sqrt(vec2f(denom) + center.xy * center.xy);
        lower = (center.xy * center.z - root) / (denom * view.projection.zw);
        upper = (center.xy * center.z + root) / (denom * view.projection.zw);
    }
    let corners = array(vec2f(0, 0), vec2f(1, 0), vec2f(0, 1), vec2f(0, 1), vec2f(1, 0), vec2f(1, 1));
    return SphereVertex(vec4f(mix(lower, upper, corners[n]), 0, 1), vec4f(center, radius));
}

struct SphereFragment {
    @location(0) color: vec4f,
    @builtin(frag_depth) depth: f32,
}

@fragment fn sphere(input: SphereVertex) -> SphereFragment {
    let ray = view_ray(input.pixel.xy);
    let center = input.sphere.xyz;
    let radius = input.sphere.w;
    let proximity = dot(center, ray);
    let perpendicular = center - proximity * ray;
    let discriminant = radius * radius - dot(perpendicular, perpendicular);
    if discriminant < 0.0 {
        discard;
    }
    let root = sqrt(discriminant);
    let near = proximity - root;
    let far = proximity + root;
    if far <= 0.0 {
        discard;
    }
    let point = ray * max(near, 0.0);
    let normal = normalize(ray * select(far, near, near > 0.0) - center);
    let light = dot(normal, normalize(vec3f(-0.4, 0.7, -0.8)));
    let mint = vec3f(0.16, 0.87, 0.58) * (0.50 + 0.50 * max(light, 0.0));
    return SphereFragment(vec4f(mint, 1), 1.0 - 0.001 / max(point.z, 0.001));
}

@fragment fn crosshair(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
    let center = floor(view.projection.xy * 0.5) + 0.5;
    let d = abs(pixel.xy - center);
    let axis = min(d.x, d.y);
    let arm = max(d.x, d.y);
    if axis > 1.0 || arm < 4.0 || arm > 9.0 {
        discard;
    }
    let color = select(vec3f(0.026, 0.046, 0.062), vec3f(0.90, 0.96, 1.0), axis < 0.5 && arm > 4.0 && arm < 9.0);
    return vec4f(color, 1.0);
}
