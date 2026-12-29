//! Public execution contracts across dependency upgrades.

use octofhir_sof::{ViewDefinition, execute, execute_parallel};
use serde_json::json;

#[tokio::test]
async fn parallel_execution_preserves_rows_indices_and_contained_keys() {
    let view = ViewDefinition::from_json(&json!({
        "resource": "Patient",
        "select": [
            {"column": [
                {"name": "id", "path": "id"},
                {"name": "ref", "path": "managingOrganization.getReferenceKey(Organization)"},
                {"name": "key", "path": "contained.getResourceKey()"}
            ]},
            {"forEach": "name", "column": [
                {"name": "index", "path": "%rowIndex", "type": "integer"},
                {"name": "family", "path": "family"}
            ]}
        ]
    }))
    .unwrap();
    let resources: Vec<_> = (0..4)
        .map(|i| {
            json!({
                "resourceType": "Patient", "id": format!("p{i}"),
                "contained": [{"resourceType": "Organization", "id": "org"}],
                "managingOrganization": {"reference": "#org"},
                "name": [{"family": "First"}, {"family": "Second"}]
            })
        })
        .collect();
    let expected: Vec<_> = (0..4)
        .flat_map(|i| {
            [
                vec![
                    json!(format!("p{i}")),
                    json!("org"),
                    json!("org"),
                    json!(0),
                    json!("First"),
                ],
                vec![
                    json!(format!("p{i}")),
                    json!("org"),
                    json!("org"),
                    json!(1),
                    json!("Second"),
                ],
            ]
        })
        .collect();
    let serial = execute(&view, &resources).await.unwrap();
    assert_eq!(serial.data, expected);
    for threads in [0, 1, 2, 8] {
        let parallel = execute_parallel(&view, &resources, threads).unwrap();
        assert_eq!(parallel.data, expected, "threads={threads}");
        assert_eq!(parallel.row_count, expected.len());
        assert_eq!(parallel.columns.len(), serial.columns.len());
    }
}

#[tokio::test]
async fn primitive_paths_keep_extension_only_positions() {
    let patient = json!({
        "resourceType":"Patient", "id":"p", "birthDate":"1990-02-04",
        "name":[{
            "family":"Doe","given":["Ann","Marie",null],
            "_given":[null,null,{"extension":[{
                "url":"http://hl7.org/fhir/StructureDefinition/data-absent-reason",
                "valueCode":"unknown"
            }]}]
        }]
    });
    let view = ViewDefinition::from_json(&json!({
        "resource":"Patient",
        "select":[{"column":[
            {"name":"values","path":"name.given.where(hasValue())","collection":true},
            {"name":"reason","path":"name.given.extension.value"},
            {"name":"paths","path":"Patient.name.given.pathname()","collection":true},
            {"name":"date_path","path":"birthDate.pathname(true)"}
        ]}]
    }))
    .unwrap();
    let row = vec![
        json!(["Ann", "Marie"]),
        json!("unknown"),
        json!([
            "Patient.name[0].given[0]",
            "Patient.name[0].given[1]",
            "Patient.name[0].given[2]"
        ]),
        json!("Patient.birthDate"),
    ];
    let resources = vec![patient; 3];
    let expected = vec![row; 3];
    assert_eq!(execute(&view, &resources).await.unwrap().data, expected);
    assert_eq!(
        execute_parallel(&view, &resources, 2).unwrap().data,
        expected
    );
}

#[tokio::test]
async fn products_keep_column_order_across_empty_and_union_branches() {
    let view = ViewDefinition::from_json(&json!({
        "resource":"Patient",
        "select":[
            {"forEach":"name","column":[{"name":"z","path":"family"}]},
            {"unionAll":[
                {"column":[{"name":"a","path":"id"}]},
                {"column":[{"name":"a","path":"gender"}]}
            ]},
            {"forEachOrNull":"telecom","column":[
                {"name":"n","path":"%rowIndex","type":"integer"},
                {"name":"value","path":"value"}
            ]},
            {"column":[{"name":"last","path":"active","type":"boolean"}]}
        ]
    }))
    .unwrap();
    let patient = json!({"resourceType":"Patient","id":"p","gender":"female","active":true,
        "name":[{"family":"Doe"},{"family":"Smith"}]});
    let expected = json!([
        ["Doe", "p", 0, null, true],
        ["Doe", "female", 0, null, true],
        ["Smith", "p", 0, null, true],
        ["Smith", "female", 0, null, true]
    ]);
    let result = execute(&view, &[patient]).await.unwrap();
    assert_eq!(json!(result.data), expected);
}
