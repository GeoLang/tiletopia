using System.Text.Json.Nodes;
using IOScene;

namespace NavisworksToIfc;

static class Viewpoints
{
    // the names of a bcf camera, in the coordinates of the ifc
    public static string JsonOf(SceneDocument scene) => new JsonArray([.. scene.Viewpoints.Select(viewpoint => new JsonObject
    {
        ["name"] = viewpoint.Name,
        ["kind"] = viewpoint.Camera.Projection == SceneProjection.Orthographic ? "orthogonal" : "perspective",
        ["cameraViewPoint"] = Vector(viewpoint.Camera.Position),
        ["cameraDirection"] = Vector((viewpoint.Camera.Target - viewpoint.Camera.Position).Normalized()),
        ["cameraUpVector"] = Vector(viewpoint.Camera.Up),
    })]).ToJsonString();

    static JsonArray Vector(Vector3d vector) => new(vector.X, vector.Y, vector.Z);
}
