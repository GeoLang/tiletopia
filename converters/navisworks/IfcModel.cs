using System.Globalization;
using IOScene;
using NwcIO;
using NwcIO.Model;
using static NavisworksToIfc.StepText;
using Vector3d = IOScene.Vector3d;

namespace NavisworksToIfc;

sealed class IfcModel(NwcDocument document, SceneDocument scene)
{
    const int Project = 1;
    const int Body = 2;
    const int WorldAxes = 3;
    const int WorldOrigin = 4;
    const double RigidTolerance = 1e-6;
    public const string IfcAttributes = "IFC";
    static readonly string[] AttributesOfTheEntity = ["GLOBALID", "NAME", "DESCRIPTION", "OBJECTTYPE", "TAG", "LONGNAME"];

    readonly double _metresPerUnit = document.MetresPerUnit!.Value;
    readonly Dictionary<int, SceneGeometry> _geometries = scene.Geometries.ToDictionary(geometry => geometry.Id);
    readonly Dictionary<int, SceneMaterial> _materials = scene.Materials.ToDictionary(material => material.Id);
    readonly Dictionary<int, int> _uses = scene.Instances.CountBy(instance => instance.GeometryId).ToDictionary();
    readonly Dictionary<int, int> _styles = [];
    readonly Dictionary<(int Geometry, int? Material), int> _shapeMaps = [];
    readonly Dictionary<NwcPropertyTab, List<int>> _entitiesByTab = new(ReferenceEqualityComparer.Instance);
    int _lastId = 20;
    int _lastRelation;
    TextWriter _ifc = TextWriter.Null;

    public List<string> Write(TextWriter ifc)
    {
        _ifc = ifc;
        ifc.Write($"""
            ISO-10303-21;
            HEADER;
            FILE_DESCRIPTION(('ViewDefinition [ReferenceView]'),'2;1');
            FILE_NAME({Text(scene.Title ?? "model")},'1970-01-01T00:00:00',(''),(''),'navisworks-to-ifc','Navisworks','');
            FILE_SCHEMA(('IFC4'));
            ENDSEC;
            DATA;
            #{Project}=IFCPROJECT('0Navisworks0Project000',$,{Text(document.RootNode!.Name)},$,$,$,$,(#{Body}),#5);
            #{Body}=IFCGEOMETRICREPRESENTATIONCONTEXT($,'Model',3,1.E-05,#{WorldAxes},$);
            #{WorldAxes}=IFCAXIS2PLACEMENT3D(#{WorldOrigin},$,$);
            #{WorldOrigin}=IFCCARTESIANPOINT((0.,0.,0.));
            #5=IFCUNITASSIGNMENT((#6,#7,#8,#9));
            #6=IFCSIUNIT(*,.LENGTHUNIT.,$,.METRE.);
            #7=IFCSIUNIT(*,.AREAUNIT.,$,.SQUARE_METRE.);
            #8=IFCSIUNIT(*,.VOLUMEUNIT.,$,.CUBIC_METRE.);
            #9=IFCSIUNIT(*,.PLANEANGLEUNIT.,$,.RADIAN.);

            """.ReplaceLineEndings("\n"));
        var roots = new ModelTree(document, scene).Roots;
        Relate("IFCRELAGGREGATES", Project, [.. roots.Select(WriteEntity)]);
        foreach (var (tab, entities) in _entitiesByTab)
        {
            WriteProperties(tab, entities);
        }

        ifc.Write("ENDSEC;\nEND-ISO-10303-21;\n");
        int withoutSurface = scene.Instances
            .Count(instance => _geometries[instance.GeometryId].Topology != SceneTopology.Triangles);
        return withoutSurface == 0 ? [] : [$"Lines and points were left out: {withoutSurface}."];
    }

    int Add(string entity)
    {
        _lastId++;
        _ifc.Write($"#{_lastId}={entity};\n");
        return _lastId;
    }

    void Relate(string relation, int parent, List<int> children)
    {
        if (children.Count == 0)
        {
            return;
        }

        string id = $"0Relation{++_lastRelation:D13}";
        Add(relation == "IFCRELCONTAINEDINSPATIALSTRUCTURE"
            ? $"{relation}('{id}',$,$,$,{References(children)},#{parent})"
            : $"{relation}('{id}',$,$,$,#{parent},{References(children)})");
    }

    int WriteEntity(Entity entity)
    {
        var node = entity.Node;
        var attributes = node.PropertyTabs.Where(tab => tab.Name == IfcAttributes)
            .SelectMany(tab => tab.Properties).ToLookup(property => property.Name, property => property);
        string? TextOf(string name) => attributes[name].FirstOrDefault()?.Value;
        string Metres(string name) =>
            attributes[name].FirstOrDefault()?.DoubleValue is { } value ? Real(value * _metresPerUnit) : "$";
        string Angle(string name)
        {
            var parts = attributes[name].Select(part => part.Value).ToList();
            return parts.Count >= 3 ? $"({string.Join(',', parts)})" : "$";
        }

        var (placement, shape) = WriteShape(entity.Instances);
        string common = $"'{entity.GlobalId}',$,{Text(node.Name)},{Text(TextOf("DESCRIPTION"))},"
            + $"{Text(TextOf("OBJECTTYPE") ?? entity.ObjectType)},#{placement},{shape}";
        string longName = Text(TextOf("LONGNAME"));
        int id = Add(entity.IfcClass switch
        {
            IfcClasses.Site => $"IFCSITE({common},{longName},.ELEMENT.,{Angle("REFLATITUDE")},{Angle("REFLONGITUDE")},{Metres("REFELEVATION")},$,$)",
            IfcClasses.Building => $"IFCBUILDING({common},{longName},.ELEMENT.,$,$,$)",
            IfcClasses.Storey => $"IFCBUILDINGSTOREY({common},{longName},.ELEMENT.,{(entity.RevitElevation is { } elevation ? Real(elevation * _metresPerUnit) : Metres("ELEVATION"))})",
            IfcClasses.Space => $"IFCSPACE({common},{longName},.ELEMENT.,$,$)",
            var element => $"{element}({common},{Text(TextOf("TAG"))}{IfcClasses.AttributesAfterTagOf(element)})",
        });
        foreach (var tab in node.PropertyTabs)
        {
            if (!_entitiesByTab.TryGetValue(tab, out var entities))
            {
                _entitiesByTab[tab] = entities = [];
            }

            entities.Add(id);
        }

        var children = entity.Children.Select(child => (child.IsSpatial, Id: WriteEntity(child))).ToList();
        Relate("IFCRELCONTAINEDINSPATIALSTRUCTURE", id,
            [.. children.Where(child => entity.IsSpatial && !child.IsSpatial).Select(child => child.Id)]);
        Relate("IFCRELAGGREGATES", id,
            [.. children.Where(child => !entity.IsSpatial || child.IsSpatial).Select(child => child.Id)]);
        return id;
    }

    void WriteProperties(NwcPropertyTab tab, List<int> entities)
    {
        bool isIfcTab = tab.InternalName == "LcIFCProperty";
        var properties = tab.Properties
            .Where(property => !string.IsNullOrEmpty(property.Value))
            .Where(property => !isIfcTab || !(tab.Name == IfcAttributes ? AttributesOfTheEntity : ["GLOBALID"]).Contains(property.Name))
            .Select(property => Add($"IFCPROPERTYSINGLEVALUE({Text(property.Name)},$,{ValueOf(property, isIfcTab)},$)"))
            .ToList();
        if (properties.Count == 0)
        {
            return;
        }

        int set = Add($"IFCPROPERTYSET('0Relation{++_lastRelation:D13}',$,{Text(tab.Name)},$,{References(properties)})");
        Add($"IFCRELDEFINESBYPROPERTIES('0Relation{++_lastRelation:D13}',$,$,$,{References(entities)},#{set})");
    }

    string ValueOf(NwcPropertyRecord property, bool isIfcTab)
    {
        double Number() => property.DoubleValue ?? double.Parse(property.Value!, CultureInfo.InvariantCulture);
        return (NwcVariantDataType)property.ValueType switch
        {
            NwcVariantDataType.Boolean => $"IFCBOOLEAN({(property.Value is "0" or "False" or "false" ? ".F." : ".T.")})",
            NwcVariantDataType.Int32 => $"IFCINTEGER({property.Value})",
            NwcVariantDataType.Double => $"IFCREAL({Real(Number())})",
            // an ifc states its area and volume units on their own, and navisworks does not keep them
            NwcVariantDataType.DoubleLength or NwcVariantDataType.DoubleArea or NwcVariantDataType.DoubleVolume
                or NwcVariantDataType.DoubleAngle when isIfcTab => $"IFCREAL({Real(Number())})",
            NwcVariantDataType.DoubleLength => $"IFCLENGTHMEASURE({Real(Number() * _metresPerUnit)})",
            NwcVariantDataType.DoubleArea => $"IFCAREAMEASURE({Real(Number() * Math.Pow(_metresPerUnit, 2))})",
            NwcVariantDataType.DoubleVolume => $"IFCVOLUMEMEASURE({Real(Number() * Math.Pow(_metresPerUnit, 3))})",
            NwcVariantDataType.DoubleAngle => $"IFCPLANEANGLEMEASURE({Real(Number())})",
            _ => $"IFCTEXT({Text(property.Value)})",
        };
    }

    (int Placement, string Shape) WriteShape(List<SceneInstance> instances)
    {
        if (instances.Count == 0)
        {
            return (Add($"IFCLOCALPLACEMENT($,#{WorldAxes})"), "$");
        }

        var origin = PoseOf(instances[0]).Apply(_geometries[instances[0].GeometryId].Vertices[0]);
        int point = Add($"IFCCARTESIANPOINT({Coordinates(origin)})");
        int placement = Add($"IFCLOCALPLACEMENT($,#{Add($"IFCAXIS2PLACEMENT3D(#{point},$,$)")})");
        // readers draw only the first representation named Body, and mapped items share one with nothing else
        bool isMapped = instances.Any(instance => _uses[instance.GeometryId] > 1 && IsRigid(PoseOf(instance)));
        var items = instances.Select(instance => isMapped
            ? WriteMappedItem(instance, origin)
            : WriteMesh(instance, PoseOf(instance), origin)).ToList();
        int representation = Add($"IFCSHAPEREPRESENTATION(#{Body},'Body','{(isMapped ? "MappedRepresentation" : "Tessellation")}',{References(items)})");
        return (placement, $"#{Add($"IFCPRODUCTDEFINITIONSHAPE($,$,(#{representation}))")}");
    }

    static Transform3d PoseOf(SceneInstance instance) => instance.Transform ?? Transform3d.Identity;

    static bool IsRigid(Transform3d pose) =>
        Math.Abs(pose.XAxis.Length - 1) < RigidTolerance && Math.Abs(pose.YAxis.Length - 1) < RigidTolerance
        && Math.Abs(Vector3d.Dot(pose.XAxis, pose.YAxis)) < RigidTolerance
        && Vector3d.Distance(Vector3d.Cross(pose.XAxis, pose.YAxis), pose.ZAxis) < RigidTolerance;

    int WriteMappedItem(SceneInstance instance, Vector3d origin)
    {
        var pose = PoseOf(instance);
        if (!IsRigid(pose))
        {
            return AddMappedItem(AddShapeMap(instance, pose, origin), Transform3d.Identity, Vector3d.Zero);
        }

        var key = (instance.GeometryId, instance.MaterialId);
        if (!_shapeMaps.TryGetValue(key, out int map))
        {
            _shapeMaps[key] = map = AddShapeMap(instance, Transform3d.Identity, Vector3d.Zero);
        }

        return AddMappedItem(map, pose, origin);
    }

    int AddShapeMap(SceneInstance instance, Transform3d pose, Vector3d origin)
    {
        int shape = Add($"IFCSHAPEREPRESENTATION(#{Body},'Body','Tessellation',(#{WriteMesh(instance, pose, origin)}))");
        return Add($"IFCREPRESENTATIONMAP(#{WorldAxes},#{shape})");
    }

    int AddMappedItem(int map, Transform3d pose, Vector3d origin)
    {
        int x = Add($"IFCDIRECTION({Coordinates(pose.XAxis)})");
        int y = Add($"IFCDIRECTION({Coordinates(pose.YAxis)})");
        int z = Add($"IFCDIRECTION({Coordinates(pose.ZAxis)})");
        int point = Add($"IFCCARTESIANPOINT({Coordinates(pose.Translation - origin)})");
        int target = Add($"IFCCARTESIANTRANSFORMATIONOPERATOR3D(#{x},#{y},#{point},1.,#{z})");
        return Add($"IFCMAPPEDITEM(#{map},#{target})");
    }

    int WriteMesh(SceneInstance instance, Transform3d pose, Vector3d origin)
    {
        var geometry = _geometries[instance.GeometryId];
        int points = ++_lastId;
        _ifc.Write($"#{points}=IFCCARTESIANPOINTLIST3D((");
        for (int vertex = 0; vertex < geometry.Vertices.Count; vertex++)
        {
            var point = pose.Apply(geometry.Vertices[vertex]) - origin;
            _ifc.Write($"{(vertex == 0 ? "" : ",")}({Millionth(point.X)},{Millionth(point.Y)},{Millionth(point.Z)})");
        }

        int faces = ++_lastId;
        _ifc.Write($"));\n#{faces}=IFCTRIANGULATEDFACESET(#{points},$,$,(");
        var indices = geometry.Indices;
        bool isMirrored = Vector3d.Dot(Vector3d.Cross(pose.XAxis, pose.YAxis), pose.ZAxis) < 0;
        for (int corner = 0; corner < indices.Count; corner += 3)
        {
            var (second, third) = isMirrored ? (corner + 2, corner + 1) : (corner + 1, corner + 2);
            _ifc.Write($"{(corner == 0 ? "" : ",")}({indices[corner] + 1},{indices[second] + 1},{indices[third] + 1})");
        }

        _ifc.Write("),$);\n");
        if (instance.MaterialId is { } material)
        {
            Add($"IFCSTYLEDITEM(#{faces},(#{StyleOf(_materials[material])}),$)");
        }

        return faces;
    }

    int StyleOf(SceneMaterial material)
    {
        if (!_styles.TryGetValue(material.Id, out int style))
        {
            var color = material.Color;
            int rgb = Add($"IFCCOLOURRGB($,{Real(color.Rf)},{Real(color.Gf)},{Real(color.Bf)})");
            int shading = Add($"IFCSURFACESTYLESHADING(#{rgb},{Real(1 - (double)color.Af)})");
            _styles[material.Id] = style = Add($"IFCSURFACESTYLE({Text(material.Name)},.BOTH.,(#{shading}))");
        }

        return style;
    }
}
