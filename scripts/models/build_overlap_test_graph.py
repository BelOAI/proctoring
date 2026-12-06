#!/usr/bin/env python3
"""Build a frame-mean test graph for the native speech-overlap contract test."""

import argparse
from pathlib import Path

import onnx
from onnx import TensorProto, helper


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    graph = helper.make_graph(
        [
            helper.make_node("Abs", ["waveform"], ["amplitudes"]),
            helper.make_node("Reshape", ["amplitudes", "shape"], ["frames"]),
            helper.make_node(
                "ReduceMean", ["frames"], ["overlap_probability"], axes=[2], keepdims=0
            ),
        ],
        "synthetic-frame-mean",
        [helper.make_tensor_value_info("waveform", TensorProto.FLOAT, [1, 1, "samples"])],
        [helper.make_tensor_value_info("overlap_probability", TensorProto.FLOAT, [1, "frames"])],
        [helper.make_tensor("shape", TensorProto.INT64, [3], [1, -1, 320])],
    )
    model = helper.make_model(graph, opset_imports=[helper.make_opsetid("", 13)], ir_version=8)
    onnx.checker.check_model(model)
    with args.output.open("xb") as output:
        output.write(model.SerializeToString())


if __name__ == "__main__":
    main()
