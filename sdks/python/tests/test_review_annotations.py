import unittest

from proctoring_sdk.client import ReviewAnnotation, ReviewAnnotationCreate


class ReviewAnnotationIntervalTests(unittest.TestCase):
    def test_interval_round_trips_through_create_and_response_models(self):
        create = ReviewAnnotationCreate(
            annotation_id="aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
            at_ms=12_000,
            ended_at_ms=18_000,
            text="Check this interval",
        )
        self.assertEqual(create.model_dump()["ended_at_ms"], 18_000)

        response = ReviewAnnotation(
            **create.model_dump(),
            session_id="bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
            sequence=3,
            created_at=1_700_000_000,
        )
        self.assertEqual(response.ended_at_ms, 18_000)

    def test_point_note_remains_backward_compatible(self):
        create = ReviewAnnotationCreate(
            annotation_id="aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
            at_ms=12_000,
            text="Point note",
        )
        self.assertIsNone(create.ended_at_ms)


if __name__ == "__main__":
    unittest.main()
