use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};
use tokito_schematic::core::*;
use uuid::Uuid;

fn rect(x: Coord, y: Coord, x2: Coord, y2: Coord) -> Rect {
    Rect::new(Point::new(x, y), Point::new(x2, y2))
}

fn id(i: usize) -> ObstacleId {
    ObstacleId(Uuid::from_u128(i as u128))
}

fn index(boxes: &[Rect]) -> SpatialIndex {
    let mut index = SpatialIndex::new(10).unwrap();
    for (i, &r) in boxes.iter().enumerate() {
        index.insert(id(i), r).unwrap();
    }
    index
}

fn request(end: Point) -> RouteRequest {
    RouteRequest::new(
        RouteEndpoint::free(Point::ORIGIN),
        RouteEndpoint::free(end),
        Grid::new(1).unwrap(),
    )
}

#[test]
fn spatial_index_query_spanning_over_one_million_buckets_succeeds() {
    let r = rect(5, 5, 6, 6);
    let index = index(&[r]);
    assert_eq!(index.query(rect(0, 0, 10000, 10000)), Ok(vec![(id(0), r)]));
}

#[test]
fn route_long_detour_over_50k_unit_steps() {
    let wall = rect(4, -39994, 6, 39994);
    let index = index(&[wall]);
    let start = Instant::now();
    let result = route(request(Point::new(10, 0)), &index);
    eprintln!("80k detour {:?} {result:?}", start.elapsed());
    let path = result.unwrap();
    assert_eq!(
        path.windows(2)
            .map(|p| p[0].x.abs_diff(p[1].x) + p[0].y.abs_diff(p[1].y))
            .sum::<u64>(),
        80000
    );
    assert!(path
        .windows(2)
        .all(|p| !Rect::new(p[0], p[1]).intersects(wall)));
}

#[test]
fn enclosed_target_exhausts_the_search() {
    let index = index(&[
        rect(8, -2, 12, -2),
        rect(8, 2, 12, 2),
        rect(8, -2, 8, 2),
        rect(12, -2, 12, 2),
    ]);
    let mut pops = 0;
    let mut progress = |n| pops = n;
    let mut control = RouteControl {
        cancel: &AtomicBool::new(false),
        on_progress: Some(&mut progress),
    };
    let start = Instant::now();
    let result = route_controlled(request(Point::new(10, 0)), &index, Some(&mut control));
    eprintln!("enclosed {:?} in {pops} pops", start.elapsed());
    // Bound the work on this fixture without a wall-clock assertion on busy CI.
    assert!((1..=100).contains(&pops));
    assert_eq!(result, Err(ControlledRouteError::Route(RouteError::NoPath)));
}

#[test]
fn spatial_queries_match_sorted_linear_scan_after_updates() {
    let mut index = SpatialIndex::new(1).unwrap();
    let mut expected = std::collections::BTreeMap::new();
    for i in (0..96).rev() {
        let x = (i * 17 % 53) as i64 - 26;
        let y = (i * 7 % 41) as i64 - 20;
        let r = rect(x, y, x + 10, y + 2);
        index.insert(id(i), r).unwrap();
        expected.insert(id(i), r);
    }
    for i in 0..24 {
        let bounds = rect(i as i64 - 12, i64::MIN, i as i64 - 12, i64::MAX);
        let hits: Vec<_> = expected
            .iter()
            .filter(|(_, r)| r.intersects(bounds))
            .map(|(&k, &v)| (k, v))
            .collect();
        assert_eq!(index.query(bounds).unwrap(), hits);
        assert_eq!(index.remove(id(i)), expected.remove(&id(i)));
        let wide = rect(i64::MIN, 0, i64::MAX, 0);
        index.insert(id(i + 32), wide).unwrap();
        expected.insert(id(i + 32), wide);
    }
    assert!(index.obstacles().eq(expected));
}

#[test]
fn extreme_coordinates_skip_unrepresentable_neighbors_but_check_required_exits() {
    let mut req = request(Point::new(i64::MAX, i64::MAX));
    req.start.point = Point::new(i64::MIN, i64::MIN);
    req.bend_mode = BendMode::HorizontalFirst;
    let empty = index(&[]);
    assert_eq!(
        route(req, &empty).unwrap(),
        [
            req.start.point,
            Point::new(i64::MAX, i64::MIN),
            req.end.point
        ]
    );
    req.start.exit = Some(Orientation::Left);
    assert_eq!(route(req, &empty), Err(RouteError::CoordinateOverflow));
    req.start.exit = None;
    req.grid = Grid::new(2).unwrap();
    assert_eq!(route(req, &empty), Err(RouteError::EndpointOffGrid));

    let mut req = request(Point::new(10, 0));
    let wall = index(&[rect(5, i64::MIN, 5, i64::MAX)]);
    assert_eq!(route(req, &wall), Err(RouteError::NoPath));
    req.clearance = i64::MAX;
    assert_eq!(route(req, &wall), Err(RouteError::NoPath));
}

#[test]
fn compressed_edges_do_not_extend_the_one_step_endpoint_exemption() {
    let mut req = request(Point::new(100, 0));
    req.grid = Grid::new(10).unwrap();
    let trapped = index(&[rect(-20, -20, 50, 20)]);
    assert_eq!(route(req, &trapped), Err(RouteError::NoPath));
    req.start.exit = Some(Orientation::Right);
    let near = index(&[rect(-20, -20, 9, 20)]);
    assert_eq!(route(req, &near).unwrap(), [Point::ORIGIN, req.end.point]);
    req.clearance = 1;
    assert_eq!(route(req, &near), Err(RouteError::NoPath));
    req.clearance = 0;
    let between = index(&[rect(3, -2, 7, 2)]);
    assert_eq!(route(req, &between), Err(RouteError::NoPath));
    std::mem::swap(&mut req.start, &mut req.end);
    assert_eq!(route(req, &between), Err(RouteError::NoPath));
}

#[test]
#[allow(deprecated)]
fn full_search_retries_outside_the_corridor_and_respects_clearance() {
    let mut req = request(Point::new(200, 0));
    req.grid = Grid::new(10).unwrap();
    req.clearance = 3;
    req.max_expansions = 0;
    // The second wall is beyond the initial corridor. Going above the
    // first wall alone would hit it, so the shortest route goes below.
    let walls = [rect(68, -86, 81, 87), rect(-20, -124, 230, -75)];
    let obstacles = index(&walls);
    let path = route(req, &obstacles).unwrap();
    assert_eq!(
        path,
        [
            Point::ORIGIN,
            Point::new(0, 100),
            Point::new(200, 100),
            req.end.point
        ]
    );
    for r in walls {
        assert!(path
            .windows(2)
            .all(|p| !Rect::new(p[0], p[1]).intersects(r.expanded(req.clearance))));
    }
}

#[test]
fn dense_maze_can_be_cancelled_before_and_during_search() {
    let walls: Vec<_> = (1..=256)
        .map(|i| {
            let y = if i % 2 == 0 { 1 } else { -1 };
            rect(i * 3, y, i * 3, -y * (1000 + i))
        })
        .collect();
    let obstacles = index(&walls);
    let req = request(Point::new(780, 0));
    let flag = AtomicBool::new(true);
    let mut control = RouteControl {
        cancel: &flag,
        on_progress: None,
    };
    assert_eq!(
        route_controlled(req, &obstacles, Some(&mut control)),
        Err(ControlledRouteError::Cancelled)
    );
    flag.store(false, Ordering::Relaxed);
    let mut last = 0;
    let mut cancelled = None;
    let mut progress = |pops| {
        assert!(pops > last);
        last = pops;
        if pops == 256 {
            cancelled = Some(Instant::now());
            flag.store(true, Ordering::Relaxed);
        }
    };
    let mut control = RouteControl {
        cancel: &flag,
        on_progress: Some(&mut progress),
    };
    let result = route_controlled(req, &obstacles, Some(&mut control));
    let elapsed = cancelled.unwrap().elapsed();
    eprintln!("cancellation latency {elapsed:?}");
    assert_eq!(result, Err(ControlledRouteError::Cancelled));
    assert_eq!(last, 256);
}

#[test]
fn legacy_errors_remain_exhaustive_and_the_old_bucket_limit_is_importable() {
    fn classify(error: RouteError) -> usize {
        match error {
            RouteError::InvalidBucketSize(_) => 1,
            RouteError::EndpointOffGrid => 2,
            RouteError::NegativeClearance => 3,
            RouteError::CoordinateOverflow => 4,
            RouteError::SpatialQueryTooLarge => MAX_SPATIAL_BUCKETS_PER_OPERATION,
            RouteError::NoPath => 5,
        }
    }
    assert_eq!(classify(RouteError::SpatialQueryTooLarge), 1_000_000);
}
