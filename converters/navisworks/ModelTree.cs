using System.Globalization;
using System.Security.Cryptography;
using System.Text;
using System.Text.RegularExpressions;
using IOScene;
using NwcIO;
using NwcIO.Model;

namespace NavisworksToIfc;

sealed class Entity(NwcNode node, string ifcClass, string globalId)
{
    public NwcNode Node { get; } = node;
    public string IfcClass { get; } = ifcClass;
    public string GlobalId { get; } = globalId;
    public string ObjectType { get; init; } = "";
    public double? RevitElevation { get; init; }
    public List<Entity> Children { get; } = [];
    public List<SceneInstance> Instances { get; } = [];
    public bool IsSpatial => IfcClasses.IsSpatial(IfcClass);
}

sealed partial class ModelTree
{
    const string Partition = "LcOaPartition";
    const string IfcProject = "LcIFCProject";
    const string IfcNodePrefix = "LcIFC";
    const string RevitLayer = "LcRevitLayer";
    const string RevitCollection = "LcRevitCollection";
    const string RevitElevationProperty = "lcldrevit_parameter_-1007102";
    const string GlobalIdCharacters = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz_$";

    readonly ILookup<int, SceneInstance> _surfacesByNode;
    readonly Dictionary<int, SceneElement> _sceneElements;
    readonly Dictionary<string, Entity> _byGlobalId = [];

    public List<Entity> Roots { get; } = [];

    public ModelTree(NwcDocument document, SceneDocument scene)
    {
        var surfaces = scene.Geometries.Where(geometry => geometry.Topology == SceneTopology.Triangles)
            .Select(geometry => geometry.Id).ToHashSet();
        _surfacesByNode = scene.Instances.Where(instance => surfaces.Contains(instance.GeometryId))
            .ToLookup(instance => (int)instance.ElementId);
        _sceneElements = scene.Elements.ToDictionary(element => (int)element.Id);
        AddModel(document.RootNode!, null, "");
    }

    [GeneratedRegex("^[0-3][0-9A-Za-z_$]{21}$")]
    private static partial Regex ValidGlobalId();

    static string GlobalIdOf(Guid guid)
    {
        var bits = new UInt128(
            System.Buffers.Binary.BinaryPrimitives.ReadUInt64BigEndian(guid.ToByteArray(bigEndian: true)),
            System.Buffers.Binary.BinaryPrimitives.ReadUInt64BigEndian(guid.ToByteArray(bigEndian: true).AsSpan(8)));
        var characters = new char[22];
        for (int index = 21; index >= 0; index--, bits >>= 6)
        {
            characters[index] = GlobalIdCharacters[(int)(bits & 63)];
        }

        return new string(characters);
    }

    static string GlobalIdOfPath(string path) =>
        GlobalIdOf(new Guid(SHA256.HashData(Encoding.UTF8.GetBytes(path)).AsSpan(0, 16)));

    void AddModel(NwcNode node, Entity? parent, string path)
    {
        var models = node.Children.Where(child => child.Class == Partition).ToList();
        if (models.Count > 0)
        {
            foreach (var (model, modelPath) in WithPaths(models, path))
            {
                AddModel(model, parent, modelPath);
            }
        }
        else if (node.Children.Any(child => child.Class == IfcProject))
        {
            AddChildren(node, null, path);
        }
        else
        {
            var building = new Entity(node, IfcClasses.Building, GlobalIdOfPath(path));
            AddChildren(node, building, path);
            KeepUnder(null, building, building.Children.Count > 0 || building.Instances.Count > 0);
        }
    }

    static IEnumerable<(NwcNode Node, string Path)> WithPaths(IEnumerable<NwcNode> nodes, string parentPath)
    {
        var earlierByName = new Dictionary<string, int>();
        foreach (var node in nodes)
        {
            int earlier = earlierByName.GetValueOrDefault(node.Name);
            earlierByName[node.Name] = earlier + 1;
            yield return (node, $"{parentPath}\n{node.Name}\n{earlier}");
        }
    }

    void AddChildren(NwcNode node, Entity? parent, string path)
    {
        foreach (var (child, childPath) in WithPaths(node.Children, path))
        {
            Add(child, parent, childPath);
        }
    }

    void KeepUnder(Entity? parent, Entity entity, bool keep)
    {
        if (keep)
        {
            (parent?.Children ?? Roots).Add(entity);
        }
    }

    void Add(NwcNode node, Entity? parent, string path)
    {
        if (node.Class == IfcProject)
        {
            AddChildren(node, null, path);
            return;
        }

        var element = _sceneElements[node.Id];
        bool isIfcNode = node.Class.StartsWith(IfcNodePrefix, StringComparison.Ordinal);
        double? revitElevation = RevitElevationOf(node);
        bool isRevitLevel = element.Kind == SceneNodeKind.Level || revitElevation is not null;
        string? knownId = KnownGlobalIdOf(node);
        string? parentKnownId = parent is null ? null : KnownGlobalIdOf(parent.Node);
        // navisworks repeats the id of an element on the nodes of its shapes
        bool isIdentified = knownId is not null && knownId != parentKnownId;
        bool isPartOfElement = parent is { IfcClass: not IfcClasses.Storey } && parentKnownId is not null;
        bool isRevitGroup = (element.LevelId is not null || node.Class is RevitLayer or RevitCollection)
            && !_surfacesByNode.Contains(node.Id);
        if (!isIdentified && !isRevitLevel && (isPartOfElement || isRevitGroup))
        {
            if (isPartOfElement)
            {
                parent!.Instances.AddRange(_surfacesByNode[node.Id]);
            }

            AddChildren(node, parent, path);
            return;
        }

        string ifcClass = isRevitLevel ? IfcClasses.Storey
            : isIfcNode ? IfcClasses.OfIfcNode(node)
            : IfcClasses.OfRevitCategory(RevitPropertyOf(node, "LcRevitPropertyElementCategory") ?? element.Category);
        if (IfcClasses.IsSpatial(ifcClass) && parent is { IsSpatial: false })
        {
            ifcClass = IfcClasses.Proxy;
        }

        string globalId = knownId ?? GlobalIdOfPath(path);
        if (_byGlobalId.TryGetValue(globalId, out var earlier))
        {
            // models of one project repeat its site, building and storeys
            if (earlier.IsSpatial && earlier.IfcClass == ifcClass)
            {
                AddChildren(node, earlier, path);
                return;
            }

            globalId = GlobalIdOfPath(path);
        }

        var entity = new Entity(node, ifcClass, globalId)
        {
            ObjectType = RevitPropertyOf(node, "LcRevitPropertyElementType") ?? element.TypeName,
            RevitElevation = revitElevation,
        };
        _byGlobalId[globalId] = entity;
        entity.Instances.AddRange(_surfacesByNode[node.Id]);
        AddChildren(node, entity, path);
        KeepUnder(parent, entity, isIfcNode || entity.Instances.Count > 0 || entity.Children.Count > 0);
    }

    static string? RevitPropertyOf(NwcNode node, string name) =>
        node.PropertyTabs.Where(tab => tab.InternalName == "LcRevitData_Element").SelectMany(tab => tab.Properties)
            .FirstOrDefault(property => property.InternalName == name)?.Value;

    static double? RevitElevationOf(NwcNode layer)
    {
        string? levelId = layer.Class != RevitLayer ? null : layer.PropertyTabs
            .Where(tab => tab.InternalName == "LcRevitId").SelectMany(tab => tab.Properties).FirstOrDefault()?.Value;
        if (levelId is null)
        {
            return null;
        }

        // the revit exporter writes the elevation of a level only in the tabs of the elements that refer to it
        var elevation = NodesOf(layer).SelectMany(node => node.PropertyTabs)
            .Where(tab => tab.Properties.Any(property =>
                property.InternalName == "LcRevitPropertyElementId" && property.Value == levelId))
            .SelectMany(tab => tab.Properties)
            .FirstOrDefault(property => property.InternalName == RevitElevationProperty);
        return elevation is null
            ? null
            : elevation.DoubleValue ?? double.Parse(elevation.Value!, CultureInfo.InvariantCulture);
    }

    static IEnumerable<NwcNode> NodesOf(NwcNode node) => node.Children.SelectMany(NodesOf).Prepend(node);

    static string? KnownGlobalIdOf(NwcNode node)
    {
        // navisworks replaces ElementGuid in a .nwd where models repeat an id, and the tab named IFC keeps the original
        var original = node.PropertyTabs.Where(tab => tab.Name == IfcModel.IfcAttributes).SelectMany(tab => tab.Properties)
            .FirstOrDefault(property => property.Name == "GLOBALID")?.Value;
        return new[] { original, node.SourceIfcGlobalId, node.IfcGlobalId }
            .FirstOrDefault(id => id is not null && ValidGlobalId().IsMatch(id))
            ?? (node.ElementGuid is { } guid ? GlobalIdOf(guid) : null);
    }
}
