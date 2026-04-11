import argparse
from enum import Enum
import os
from typing import List, Optional
from dataclasses import dataclass
import matplotlib.pyplot as plt
import matplotlib.cm as cm
import vtracer

import numpy as np
import cv2
from svgpathtools import svg2paths


SCALE = 0.5          # mm per pixel
FLATTEN_RESOLUTION = 1.0  # smaller = smoother drawing

class ActionType(Enum):
    WAYPOINT = 0
    LIFT = 1
    DROP = 2

@dataclass(frozen = True)
class Waypoint:
    x: int
    y: int

@dataclass(frozen = True)
class Action:
    type: ActionType
    waypoint: Optional[Waypoint]
    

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


def svg_to_paths(svg_path: str) -> List[List[Waypoint]]:
    paths, _ = svg2paths(svg_path)
    all_paths = []
    for path in paths:
        pts = flatten_path(path, FLATTEN_RESOLUTION)
        if len(pts) > 1:
            all_paths.append([Waypoint(x, y) for x, y in pts])
    return all_paths

def points_to_commands(paths: List[List[Waypoint]]) -> List[Action]:
    commands: List[Action] = []
    pen_down = False
    for path in paths:
        # Move to start point (pen up)
        if pen_down:
            commands.append(Action(ActionType.LIFT, None))
            pen_down = False

        start = path[0]
        commands.append(Action(ActionType.WAYPOINT, Waypoint(start.x, start.y)))

        # Drop pen to start drawing
        commands.append(Action(ActionType.DROP, None))
        pen_down = True

        # Draw rest of path
        for point in path[1:]:
            commands.append(Action(ActionType.WAYPOINT, Waypoint(point.x, point.y)))

    # End with pen up
    if pen_down:
        commands.append(Action(ActionType.LIFT, None))

    return commands

def visualize_waypoints(image: cv2.Mat, waypoints: List[List[Waypoint]]):
    plt.imshow(image, cmap='gray')
    cmap = cm.get_cmap('Reds')
    n = len(waypoints)
    for i, path in enumerate(waypoints):
        xs = [wp.x / SCALE for wp in path]
        ys = [wp.y / SCALE for wp in path]

        color = cmap((i + 1) / n)
        plt.plot(xs, ys, color=color)
    plt.show()

def visualize_actions(image: cv2.Mat, actions: List[Action]):
    # plt.imshow(image, cmap='gray')
    n = len(actions)
    cmap = cm.get_cmap('Reds')
    n = len(actions)

    for i, action in enumerate(actions):
        if action.type == ActionType.WAYPOINT:
            xs = [action.waypoint.x / SCALE]
            ys = [action.waypoint.y / SCALE]
            color = cmap((i + 1) / n)
            plt.plot(xs, ys, 'o', color=color)

    plt.show()

def visualize_svg_flatten(svg_file, step=1.0):
    paths, _ = svg2paths(svg_file)

    plt.figure()

    for path in paths:
        pts = flatten_path(path, step)

        if len(pts) < 2:
            continue

        xs, ys = zip(*pts)

        plt.plot(xs, ys)

    plt.gca().set_aspect('equal')
    plt.gca().invert_yaxis()  # important: SVG Y axis is top-down
    plt.title(f"Flattened SVG (step={step})")
    plt.show()


def main():
    IMG_PATH = "/Users/rbenefo/Desktop/not-very-intuitive-robot/skills/draw_waypoints/patrick.png"
    SVG_PATH = "/Users/rbenefo/Desktop/not-very-intuitive-robot/skills/draw_waypoints/out.svg"
    vtracer.convert_image_to_svg_py(IMG_PATH, SVG_PATH)
    
    img = cv2.imread(IMG_PATH, cv2.IMREAD_GRAYSCALE)
    assert img is not None

    visualize_svg_flatten(SVG_PATH, step=2.0)
    # paths = svg_to_paths(SVG_PATH)
    # actions = points_to_commands(paths)
    # # visualize_actions(img, actions)
    # visualize_waypoints(img, paths)
    breakpoint()
    

if __name__ == "__main__":
    main()