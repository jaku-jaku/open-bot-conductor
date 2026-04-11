import argparse
from enum import Enum
import os
from typing import List, Optional
from dataclasses import dataclass
import matplotlib.pyplot as plt
import matplotlib.cm as cm

import numpy as np
import cv2

SCALE = 0.5          # mm per pixel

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
    

def _skeletonize(img: cv2.Mat) -> cv2.Mat:
    """Use OpenCV thinning (fallback if ximgproc unavailable)"""
    skel = np.zeros(img.shape, np.uint8)
    element = cv2.getStructuringElement(cv2.MORPH_CROSS, (3, 3))
    done = False

    while not done:
        eroded = cv2.erode(img, element)
        temp = cv2.dilate(eroded, element)
        temp = cv2.subtract(img, temp)
        skel = cv2.bitwise_or(skel, temp)
        img = eroded.copy()

        if cv2.countNonZero(img) == 0:
            done = True

        return skel

def image_to_waypoints(image: cv2.Mat) -> List[Waypoint]:
    ## Binarize the image
    _, binary = cv2.threshold(image, 200, 255, cv2.THRESH_BINARY_INV)
    
    # Clean noise
    binary = cv2.medianBlur(binary, 3)
    # plt.imshow(binary, cmap='gray')
    # plt.title("Binary")
    # plt.show()

    # Skeletonize
    skel = _skeletonize(binary)
    plt.imshow(skel)
    plt.title("Skeleton")
    plt.show()
    breakpoint()
    
    # Find Contours
    contours, _ = cv2.findContours(
        skel, cv2.RETR_LIST, cv2.CHAIN_APPROX_NONE
    )
    canvas = np.zeros_like(skel)

    # Draw contours
    cv2.drawContours(canvas, contours, -1, 255, 1)

    cv2.imshow("Contours", canvas)
    cv2.waitKey(0)
    cv2.destroyAllWindows()
    paths = []

    for cnt in contours:
        if len(cnt) < 10:
            continue

        # # Simplify path slightly
        # epsilon = 1.0
        # approx = cv2.approxPolyDP(cnt, epsilon, False)
        path = []
        for p in cnt:
            x, y = p[0]

            # Convert to robot coordinates
            path.append(Waypoint(x * SCALE, y * SCALE))

        if len(path) > 1:
            paths.append(path)

    return paths

def visualize_paths(image: cv2.Mat, paths: List[List[Waypoint]]):
    plt.imshow(image, cmap='gray')
    n = len(paths)
    cmap = cm.get_cmap('Reds')

    for i, path in enumerate(paths):
        xs = [wp.x / SCALE for wp in path]
        ys = [wp.y / SCALE for wp in path]

        color = cmap((i + 1) / n)
        plt.plot(xs, ys, color=color)

    plt.show()

def main():
    # parser = argparse.ArgumentParser()
    # parser.add_argument("file_path", help="file_path")
    # args = parser.parse_args()
    FILE_PATH = "/Users/rbenefo/Desktop/not-very-intuitive-robot/skills/draw_waypoints/patrick.png"
    assert os.path.exists(FILE_PATH)
    img = cv2.imread(FILE_PATH, cv2.IMREAD_GRAYSCALE)
    assert img is not None
    
    paths = image_to_waypoints(img)
    visualize_paths(img, paths)
    breakpoint()
    

if __name__ == "__main__":
    main()