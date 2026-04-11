from svgpathtools import svg2paths
import numpy as np
import vtracer

# --- Parameters ---
FLATTEN_RESOLUTION = 1.0  # smaller = smoother drawing

def flatten_path(path, step=1.0):
    """Convert SVG path (curves included) into points."""
    points = []
    for segment in path:
        length = segment.length()
        num_samples = max(int(length / step), 1)

        for i in range(num_samples + 1):
            t = i / num_samples
            point = segment.point(t)
            points.append((point.real, point.imag))
    return points


def svg_to_points():
    IN_PATH = "/Users/rbenefo/Desktop/not-very-intuitive-robot/skills/draw_waypoints/patrick.png"
    OUT_PATH = "/Users/rbenefo/Desktop/not-very-intuitive-robot/skills/draw_waypoints/out.svg"
    vtracer.convert_image_to_svg_py(IN_PATH, OUT_PATH)

    paths, _ = svg2paths(OUT_PATH)

    all_paths = []
    for path in paths:
        pts = flatten_path(path, FLATTEN_RESOLUTION)
        if len(pts) > 1:
            all_paths.append(pts)

    return all_paths


def points_to_commands(paths):
    commands = []

    pen_down = False

    for path in paths:
        if not path:
            continue

        # Move to start point (pen up)
        if pen_down:
            commands.append("LIFT")
            pen_down = False

        start = path[0]
        commands.append(f"WAYPOINT {start[0]} {start[1]}")

        # Drop pen to start drawing
        commands.append("DROP")
        pen_down = True

        # Draw rest of path
        for x, y in path[1:]:
            commands.append(f"WAYPOINT {x} {y}")

    # End with pen up
    if pen_down:
        commands.append("LIFT")

    return commands


if __name__ == "__main__":
    FILE_PATH = "/Users/rbenefo/Desktop/not-very-intuitive-robot/skills/draw_waypoints/patrick.png"

    paths = svg_to_points()
    cmds = points_to_commands(paths)

    for c in cmds:
        print(c)